// SPDX-License-Identifier: MPL-2.0
//! Sprite clip editor tests: build from sheet cells, per-frame durations, undo, preview, save and
//! putting a clip on a sprite entity, through the functions and the agent call.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::command::undo_world;
use crate::gameplay_panel::reason_of;

const REL: &str = "anim/hero_walk.data.ron";

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    let handler = methods()
        .into_iter()
        .find(|(m, _)| m.name == "editor.sprite_clip_edit")
        .map(|(_, h)| h)
        .expect("registered");
    handler(world, &params)
}

fn reason(result: Result<Value, RpcError>) -> String {
    reason_of(&result.expect_err("refused")).unwrap_or_default()
}

/// A world with an open project and an undo stack.
fn fixture() -> (World, PathBuf) {
    let root = regia_test_utils::unique_temp_dir("sprite-clip-editor");
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    world.insert_resource(UndoStack::new());
    (world, root)
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn clip(world: &World) -> SpriteClip {
    world
        .resource::<SpriteClipEditor>()
        .doc()
        .expect("active clip")
        .clip
        .clone()
}

/// A four-frame walk from row 1 of a 32 x 32 sheet, with a long third frame.
fn walk(world: &mut World) {
    call(
        world,
        json!({ "op": "new", "path": REL, "sheet": "sprites/hero.atlas.ron", "cell_size": [32, 32] }),
    )
    .expect("new");
    call(
        world,
        json!({ "op": "add_frames", "row": 1, "count": 4, "duration_ms": 100 }),
    )
    .expect("add");
    call(
        world,
        json!({ "op": "set_frame", "index": 2, "duration_ms": 300 }),
    )
    .expect("retime");
}

#[test]
fn a_clip_built_from_sheet_cells_saves_as_a_data_asset_the_runtime_reads() {
    let (mut world, root) = fixture();
    walk(&mut world);
    let answer = call(&mut world, json!({ "op": "save" })).expect("save");
    assert!(answer["written"].as_u64().expect("bytes") > 0);
    assert_eq!(answer["dirty"], json!(false));
    assert_eq!(answer["cycle_ms"], json!(600));
    assert_eq!(answer["frames"][2]["rect"], json!([64, 32, 32, 32]));
    assert_eq!(answer["frames"][3]["start_ms"], json!(500));

    // The file is a SpriteClip data asset: the runtime's own reader gets the same clip back.
    let text = std::fs::read_to_string(root.join(REL)).expect("read");
    let mut registry = TypeRegistry::default();
    registry.register::<SpriteClip>();
    registry.register_type_data::<SpriteClip, ReflectAsset>();
    let file = DataAssetFile::parse(&text, &registry).expect("parse");
    let read = file
        .value
        .downcast_ref::<SpriteClip>()
        .expect("a sprite clip")
        .clone();
    assert_eq!(read, clip(&world));
    assert_eq!(read.frames.len(), 4);
    assert_eq!(read.frames[2], ClipFrame::new(2, 1, 300));
    assert_eq!(read.sheet, "sprites/hero.atlas.ron");

    // Reopening reads the same clip; an unedited clip saves nothing.
    let mut fresh = fixture().0;
    fresh.insert_resource(crate::agent_ext::EditorProject { root: Some(root) });
    let opened = call(&mut fresh, json!({ "path": REL })).expect("open");
    assert_eq!(opened["frame_count"], json!(4));
    assert_eq!(opened["dirty"], json!(false));
    let again = call(&mut fresh, json!({ "op": "save" })).expect("save");
    assert_eq!(again["written"], json!(0));
}

#[test]
fn every_clip_edit_is_one_undo_step_and_a_duration_drag_coalesces() {
    let (mut world, _root) = fixture();
    walk(&mut world);
    // new is not an edit; add_frames and set_frame are one step each.
    assert_eq!(depth(&world), 2);

    // A drag on one frame's duration is one step; another frame starts a new one.
    for ms in [120, 140, 160] {
        call(
            &mut world,
            json!({ "op": "set_frame", "index": 0, "duration_ms": ms }),
        )
        .expect("drag");
    }
    assert_eq!(depth(&world), 3);
    call(
        &mut world,
        json!({ "op": "set_frame", "index": 1, "duration_ms": 50 }),
    )
    .expect("other");
    assert_eq!(depth(&world), 4);

    // Grid, order and removal are one step each, even when one call sets several fields.
    call(
        &mut world,
        json!({ "op": "set", "cell_size": [16, 16], "spacing": [1, 1], "looping": false }),
    )
    .expect("set");
    call(&mut world, json!({ "op": "move_frame", "index": 3, "to": 0 })).expect("move");
    call(
        &mut world,
        json!({ "op": "remove_frames", "index": 1, "count": 2 }),
    )
    .expect("remove");
    assert_eq!(depth(&world), 7);
    assert_eq!(clip(&world).frames.len(), 2);

    // A change that changes nothing is no step.
    let same = call(&mut world, json!({ "op": "set", "looping": false })).expect("no-op");
    assert_eq!(same["changed"], json!(false));
    assert_eq!(depth(&world), 7);

    // Undo walks back step by step to the clip as add_frames left it.
    for _ in 0..6 {
        assert!(undo_world(&mut world));
    }
    let back = clip(&world);
    assert_eq!(back.frames, row_frames(1, 0, 4, 100));
    assert_eq!((back.cell_width, back.cell_height, back.looping), (32, 32, true));
    assert!(crate::command::redo_world(&mut world));
    assert_eq!(clip(&world).frames[2].duration_ms, 300);
}

#[test]
fn undo_lands_on_its_own_clip_after_another_becomes_active() {
    let (mut world, _root) = fixture();
    walk(&mut world);
    call(
        &mut world,
        json!({ "op": "new", "path": "anim/hero_idle.data.ron", "cell_size": [32, 32] }),
    )
    .expect("second clip");
    call(
        &mut world,
        json!({ "op": "add_frames", "cells": [[0, 0], [1, 0]] }),
    )
    .expect("idle frames");

    assert!(undo_world(&mut world)); // the idle frames
    assert!(undo_world(&mut world)); // the walk's long third frame
    let editor = world.resource::<SpriteClipEditor>();
    assert!(
        editor
            .doc_at("anim/hero_idle.data.ron")
            .expect("idle")
            .clip
            .frames
            .is_empty()
    );
    let walk = &editor.doc_at(REL).expect("walk").clip;
    assert_eq!(walk.frames[2].duration_ms, 100);
    // Opening the dirty walk again keeps its in-memory state (it has never been saved).
    let answer = call(&mut world, json!({ "path": REL })).expect("reopen");
    assert_eq!(answer["frame_count"], json!(4));
    assert_eq!(answer["open_clips"], json!(["anim/hero_idle.data.ron", REL]));
}

#[test]
fn a_refused_edit_changes_nothing_and_names_its_reason() {
    let (mut world, root) = fixture();
    assert_eq!(reason(call(&mut world, json!({}))), "sprite_clip_no_clip");
    assert_eq!(
        reason(call(
            &mut world,
            json!({ "op": "new", "path": "../escape.data.ron" })
        )),
        "sprite_clip_bad_path"
    );
    assert_eq!(
        reason(call(&mut world, json!({ "op": "new", "path": "anim/walk.png" }))),
        "sprite_clip_bad_path"
    );
    walk(&mut world);
    let before = clip(&world);
    let steps = depth(&world);

    // All or nothing: a good field next to a bad one is not applied.
    let bad = call(
        &mut world,
        json!({ "op": "set", "looping": false, "cell_size": [0, 8] }),
    );
    assert_eq!(reason(bad), "sprite_clip_bad_value");
    let zero = call(
        &mut world,
        json!({ "op": "set_frame", "index": 0, "duration_ms": 0 }),
    );
    assert_eq!(reason(zero), "sprite_clip_bad_value");
    let long = call(
        &mut world,
        json!({ "op": "set_frame", "index": 0, "duration_ms": 3_600_001 }),
    );
    assert_eq!(reason(long), "sprite_clip_bad_value");
    let missing = call(&mut world, json!({ "op": "move_frame", "index": 0, "to": 9 }));
    assert_eq!(reason(missing), "sprite_clip_bad_index");
    let past = call(
        &mut world,
        json!({ "op": "add_frames", "cells": [[0, 0]], "index": 9 }),
    );
    assert_eq!(reason(past), "sprite_clip_bad_index");
    let huge = call(&mut world, json!({ "op": "add_frames", "row": 0, "count": 5000 }));
    assert_eq!(reason(huge), "sprite_clip_too_many_frames");
    let op = call(&mut world, json!({ "op": "explode" }));
    assert_eq!(reason(op), "sprite_clip_bad_op");
    assert_eq!(clip(&world), before);
    assert_eq!(depth(&world), steps);

    // Wrong JSON types are invalid_params, never coerced.
    for params in [
        json!({ "op": "set_frame", "index": "0", "duration_ms": 50 }),
        json!({ "op": "set_frame", "index": 0, "duration_ms": 1.5 }),
        json!({ "op": "set_frame", "index": -1, "duration_ms": 50 }),
        json!({ "op": "set", "cell_size": [16] }),
        json!({ "op": "set", "looping": "yes" }),
        json!({ "op": "add_frames", "cells": [[0, "a"]] }),
        json!({ "op": 3 }),
    ] {
        let e = call(&mut world, params.clone()).expect_err("typed");
        assert_eq!(e.code, regia_agent::protocol::INVALID_PARAMS, "{params}");
    }
    assert_eq!(clip(&world), before);

    // A path that exists is opened, not overwritten by new; another data asset type is refused.
    call(&mut world, json!({ "op": "save" })).expect("save");
    let mut other = fixture().0;
    other.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    assert_eq!(
        reason(call(&mut other, json!({ "op": "new", "path": REL }))),
        "sprite_clip_exists"
    );
    let text = clip_to_ron(&SpriteClip::default()).expect("serialize");
    assert!(text.contains("regia_2d::frame_clip::SpriteClip"), "{text}");
    let loot = text.replace("regia_2d::frame_clip::SpriteClip", "game::Loot");
    std::fs::write(root.join("anim/other.data.ron"), loot).expect("write");
    assert_eq!(
        reason(call(&mut other, json!({ "path": "anim/other.data.ron" }))),
        "sprite_clip_wrong_type"
    );
    std::fs::write(root.join("anim/broken.data.ron"), "(not ron").expect("write");
    assert_eq!(
        reason(call(&mut other, json!({ "path": "anim/broken.data.ron" }))),
        "sprite_clip_parse_failed"
    );
    assert_eq!(
        reason(call(&mut other, json!({ "path": "anim/missing.data.ron" }))),
        "sprite_clip_io_failed"
    );
}

#[test]
fn the_preview_follows_per_frame_durations_and_stays_off_the_undo_stack() {
    let (mut world, _root) = fixture();
    walk(&mut world);
    let steps = depth(&world);
    // Frames start at 0, 100, 200 and 500 ms (the third lasts 300 ms).
    for (time, frame) in [(0, 0), (99, 0), (100, 1), (250, 2), (499, 2), (500, 3), (650, 0)] {
        let answer = call(&mut world, json!({ "op": "preview", "time_ms": time })).expect("seek");
        assert_eq!(answer["preview"]["frame"], json!(frame), "at {time} ms");
    }
    let answer = call(&mut world, json!({ "op": "preview", "frame": 3 })).expect("frame");
    assert_eq!(answer["preview"]["time_ms"], json!(500));
    assert_eq!(answer["preview"]["rect"], json!([96, 32, 32, 32]));
    // Stepping wraps when the clip loops.
    let answer = call(&mut world, json!({ "op": "preview", "step": 1 })).expect("step");
    assert_eq!(answer["preview"]["frame"], json!(0));
    let answer = call(&mut world, json!({ "op": "preview", "step": -1 })).expect("back");
    assert_eq!(answer["preview"]["frame"], json!(3));

    // Playback advances with editor time and wraps.
    call(
        &mut world,
        json!({ "op": "preview", "frame": 0, "playing": true }),
    )
    .expect("play");
    tick_preview(&mut world, 250);
    assert_eq!(world.resource::<SpriteClipEditor>().preview_frame(), Some(2));
    // Re-passing the active clip's path keeps its preview state.
    let same_path = call(&mut world, json!({ "op": "get", "path": REL })).expect("same path");
    assert_eq!(same_path["preview"]["time_ms"], json!(250));
    assert_eq!(same_path["preview"]["playing"], json!(true));
    tick_preview(&mut world, 400);
    assert_eq!(world.resource::<SpriteClipEditor>().preview().time_ms, 50);

    // A clip that plays once holds its last frame and reports it finished.
    call(&mut world, json!({ "op": "set", "looping": false })).expect("one shot");
    let answer = call(&mut world, json!({ "op": "preview", "time_ms": 10_000 })).expect("seek");
    assert_eq!(answer["preview"]["frame"], json!(3));
    assert_eq!(answer["preview"]["finished"], json!(true));
    let answer = call(&mut world, json!({ "op": "preview", "step": 5 })).expect("clamp");
    assert_eq!(answer["preview"]["frame"], json!(3));

    // Only the looping change went on the stack.
    assert_eq!(depth(&world), steps + 1);
    let (mut empty, _) = fixture();
    call(&mut empty, json!({ "op": "new", "path": REL })).expect("empty clip");
    assert_eq!(
        reason(call(&mut empty, json!({ "op": "preview", "time_ms": 5 }))),
        "sprite_clip_empty"
    );
}

#[test]
fn assigning_a_clip_makes_a_sprite_entity_play_it_in_one_undo_step() {
    let (mut world, _root) = fixture();
    walk(&mut world);
    let sprite = world
        .spawn(Sprite {
            atlas: "sprites/old.atlas.ron".into(),
            ..Sprite::default()
        })
        .id();
    let plain = world.spawn_empty().id();
    let steps = depth(&world);

    let refused = call(&mut world, json!({ "op": "assign", "entity": plain.to_bits() }));
    assert_eq!(reason(refused), "sprite_clip_not_a_sprite");
    assert!(world.get::<SpriteClipPlayer>(plain).is_none());
    let gone = call(
        &mut world,
        json!({ "op": "assign", "entity": u64::from(u32::MAX - 3) }),
    );
    assert!(gone.is_err());

    let answer = call(&mut world, json!({ "op": "assign", "entity": sprite.to_bits() })).expect("assign");
    assert_eq!(answer["entity"], json!(sprite.to_bits()));
    assert_eq!(depth(&world), steps + 1);
    let player = world.get::<SpriteClipPlayer>(sprite).expect("player");
    assert_eq!(player.clip_path, REL);
    assert_eq!(player.clip, clip(&world));
    let shown = world.get::<Sprite>(sprite).expect("sprite");
    assert_eq!(shown.atlas, "sprites/hero.atlas.ron");
    assert_eq!(
        shown.source,
        SpriteSource::Rect {
            rect: [0, 32, 32, 32]
        }
    );

    // The runtime plays it: 250 ms in, the sprite shows the third (long) frame.
    let mut time = regia_app::Time::default();
    time.advance(Duration::from_millis(250));
    world.insert_resource(time);
    let mut schedule = Schedule::default();
    schedule.add_systems(regia_2d::play_sprite_clips);
    schedule.run(&mut world);
    let shown = world.get::<Sprite>(sprite).expect("sprite");
    assert_eq!(
        shown.source,
        SpriteSource::Rect {
            rect: [64, 32, 32, 32]
        }
    );

    // One undo removes the player and restores the sprite as it was.
    assert!(undo_world(&mut world));
    assert!(world.get::<SpriteClipPlayer>(sprite).is_none());
    let restored = world.get::<Sprite>(sprite).expect("sprite");
    assert_eq!(restored.atlas, "sprites/old.atlas.ron");
    assert_eq!(restored.source, SpriteSource::default());
}

#[test]
fn the_functions_and_the_agent_share_one_model() {
    let (mut world, _root) = fixture();
    new_clip(&mut world, REL, SpriteClip::default()).expect("new");
    assert!(edit_clip(&mut world, &[ClipChange::Insert(None, row_frames(0, 2, 3, 80))]).expect("add"));
    assert!(edit_clip(&mut world, &[ClipChange::AllDurations(40)]).expect("all"));
    let answer = call(&mut world, json!({ "op": "get" })).expect("get");
    assert_eq!(answer["frame_count"], json!(3));
    assert_eq!(answer["cycle_ms"], json!(120));
    assert_eq!(answer["frames"][0]["column"], json!(2));
    assert_eq!(answer["undo_depth"], json!(2));
    let answer = call(
        &mut world,
        json!({ "op": "set_frame", "all": true, "duration_ms": 60 }),
    )
    .expect("all");
    assert_eq!(answer["cycle_ms"], json!(180));
    assert_eq!(
        answer["undo_depth"],
        json!(2),
        "a second all-durations change coalesces"
    );
    let answer = call(
        &mut world,
        json!({ "op": "set_frame", "index": 1, "column": 7, "row": 2 }),
    )
    .expect("cell");
    assert_eq!(answer["frames"][1]["rect"], json!([112, 32, 16, 16]));
}

/// Runs one headless egui frame of [`panel::sprite_clip_panel`] with custom input events and
/// returns the frame's AccessKit tree update when AccessKit is enabled.
fn draw_panel_frame(
    ctx: &egui::Context,
    world: &mut World,
    mut events: Vec<egui::Event>,
    dt_secs: f32,
) -> Option<egui::accesskit::TreeUpdate> {
    if !events.iter().any(|ev| matches!(ev, egui::Event::PointerMoved(_))) {
        events.insert(0, egui::Event::PointerMoved(egui::pos2(400.0, 400.0)));
    }
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1100.0, 760.0),
        )),
        predicted_dt: dt_secs,
        events,
        ..egui::RawInput::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            panel::sprite_clip_panel(ui, world);
        });
    });
    output.textures_delta.clear();
    output.platform_output.accesskit_update
}

fn key_event(key: egui::Key, shift: bool) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers {
            shift,
            ..egui::Modifiers::NONE
        },
    }
}

/// Writes a small valid PNG sheet of `width` × `height` pixels at `path`.
fn write_test_png(path: &std::path::Path, width: u32, height: u32) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create sheet dir");
    }
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 120, 40, 255]));
    img.save(path).expect("save png");
}

#[test]
fn sprite_clip_panel_draws_grid_strip_timeline_and_ticks_preview() {
    let (mut world, root) = fixture();
    let sheet_rel = "assets/sprites/hero.png";
    write_test_png(&root.join(sheet_rel), 64, 32);

    new_clip(
        &mut world,
        REL,
        SpriteClip {
            sheet: sheet_rel.to_owned(),
            cell_width: 32,
            cell_height: 32,
            ..SpriteClip::default()
        },
    )
    .expect("new");
    edit_clip(&mut world, &[ClipChange::Insert(None, row_frames(0, 0, 2, 100))]).expect("add");
    let undo_before = depth(&world);

    let ctx = egui::Context::default();
    let _ = draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0);

    // The 64x32 sheet with 32x32 cells yields a 2x1 grid and caches its texture.
    let clip_snapshot = clip(&world);
    assert_eq!(panel::grid_dimensions(&clip_snapshot, Some([64, 32])), (2, 1));
    assert_eq!(
        panel::rect_to_uv([32, 0, 32, 32], [64, 32]),
        egui::Rect::from_min_max(egui::pos2(0.5, 0.0), egui::pos2(1.0, 1.0))
    );
    let state = world.resource::<panel::SpriteClipPanelState>();
    assert_eq!(state.drawn_grid_cells, 2);
    assert_eq!(state.drawn_strip_frames, 2);
    assert_eq!(state.drawn_timeline_frames, 2);

    // Start preview playback; drawing advances time_ms and frame without touching UndoStack.
    set_preview_playing(&mut world, true);
    let _ = draw_panel_frame(&ctx, &mut world, vec![], 0.06);
    let _ = draw_panel_frame(&ctx, &mut world, vec![], 0.06);
    let editor = world.resource::<SpriteClipEditor>();
    assert!(editor.preview().time_ms >= 100, "preview advanced while playing");
    assert_eq!(editor.preview_frame(), Some(1));
    assert_eq!(
        depth(&world),
        undo_before,
        "preview playback stays off the undo stack"
    );

    // Verify Panel::SpriteClip is wired into the built-in panel list and has a stable id/title.
    assert_eq!(crate::shell::Panel::SpriteClip.id(), "sprite_clip");
    assert_eq!(crate::shell::Panel::SpriteClip.title(), "Sprite Clip");
    assert!(
        crate::editor_layout::BUILT_IN_PANELS.contains(&crate::shell::Panel::SpriteClip),
        "Panel::SpriteClip must be in BUILT_IN_PANELS"
    );
}

#[test]
fn sprite_clip_panel_keyboard_and_a11y_work_at_both_ui_scales() {
    let (mut world, _root) = fixture();
    walk(&mut world);
    let sprite_entity = world.spawn(Sprite::default()).id();
    world
        .get_resource_or_insert_with(crate::selection::Selection::default)
        .select(sprite_entity, crate::selection::SelectMode::Replace);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    // Check accessible names at both 1.0x and 1.5x ui_scale.
    for scale in [1.0_f32, 1.5_f32] {
        ctx.set_zoom_factor(scale);
        let update =
            draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0).expect("AccessKit tree update present");
        let unnamed = crate::a11y_audit::unnamed_widgets(&update);
        assert!(
            unnamed.is_empty(),
            "scale {scale}: every interactive control must have an accessible name, unnamed: {unnamed:?}"
        );
        let names = crate::a11y_audit::widget_names(&update);
        assert!(
            names.iter().any(|(_, n)| n.contains("Add sheet cell")),
            "grid cells must have accessible names: {names:?}"
        );
        assert!(
            names.iter().any(|(_, n)| n.contains("Frame 1")),
            "frame chips must have accessible names: {names:?}"
        );
        assert!(
            names.iter().any(|(_, n)| n.contains("Timeline frame 1")),
            "timeline blocks must have accessible names: {names:?}"
        );
    }
    ctx.set_zoom_factor(1.0);

    let base_depth = depth(&world);

    // ArrowRight moves selection to frame 1 and seeks preview without pushing an undo step.
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::ArrowRight, false)],
        1.0 / 60.0,
    );
    assert_eq!(
        world.resource::<panel::SpriteClipPanelState>().selected_frame,
        Some(1)
    );
    assert_eq!(world.resource::<SpriteClipEditor>().preview_frame(), Some(1));
    assert_eq!(depth(&world), base_depth);

    // ArrowLeft returns to frame 0.
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::ArrowLeft, false)],
        1.0 / 60.0,
    );
    assert_eq!(
        world.resource::<panel::SpriteClipPanelState>().selected_frame,
        Some(0)
    );
    assert_eq!(depth(&world), base_depth);

    // Plus twice increases frame 0 duration from 100 -> 110 -> 120 ms and coalesces into ONE undo step.
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Plus, false)],
        1.0 / 60.0,
    );
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Plus, false)],
        1.0 / 60.0,
    );
    assert_eq!(clip(&world).frames[0].duration_ms, 120);
    assert_eq!(
        depth(&world),
        base_depth + 1,
        "repeated duration retimes coalesce"
    );

    // Minus decreases frame 0 duration to 110 ms, still coalesced with the same frame key.
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Minus, false)],
        1.0 / 60.0,
    );
    assert_eq!(clip(&world).frames[0].duration_ms, 110);
    assert_eq!(depth(&world), base_depth + 1);

    // Space toggles playback on and off without pushing an undo step.
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Space, false)],
        1.0 / 60.0,
    );
    assert!(world.resource::<SpriteClipEditor>().preview().playing);
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Space, false)],
        1.0 / 60.0,
    );
    assert!(!world.resource::<SpriteClipEditor>().preview().playing);
    assert_eq!(depth(&world), base_depth + 1);

    // End seeks to last frame; Home returns to frame 0 (both view state, off undo stack).
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::End, false)],
        1.0 / 60.0,
    );
    assert_eq!(world.resource::<SpriteClipEditor>().preview_frame(), Some(3));
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Home, false)],
        1.0 / 60.0,
    );
    assert_eq!(world.resource::<SpriteClipEditor>().preview_frame(), Some(0));
    assert_eq!(depth(&world), base_depth + 1);

    // Shift+ArrowRight reorders frame 0 to index 1 (one undo step).
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::ArrowRight, true)],
        1.0 / 60.0,
    );
    assert_eq!(clip(&world).frames[1].duration_ms, 110);
    assert_eq!(depth(&world), base_depth + 2);

    // Delete removes the selected frame (one undo step).
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![key_event(egui::Key::Delete, false)],
        1.0 / 60.0,
    );
    assert_eq!(clip(&world).frames.len(), 3);
    assert_eq!(depth(&world), base_depth + 3);
}

#[test]
fn sprite_clip_panel_virtualizes_long_clips() {
    let (mut world, _root) = fixture();
    let long_clip = SpriteClip {
        cell_width: 16,
        cell_height: 16,
        frames: (0..2048)
            .map(|i| ClipFrame::new((i % 16) as u32, (i / 16) as u32, 100))
            .collect(),
        ..SpriteClip::default()
    };
    new_clip(&mut world, REL, long_clip).expect("new 2048-frame clip");

    let ctx = egui::Context::default();
    let _ = draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0);

    let state = world.resource::<panel::SpriteClipPanelState>();
    assert!(
        state.drawn_strip_frames > 0 && state.drawn_strip_frames < 32,
        "frame strip must be virtualized for 2048 frames, drew {}",
        state.drawn_strip_frames
    );
    assert!(
        state.drawn_timeline_frames > 0 && state.drawn_timeline_frames < 64,
        "timeline must be virtualized for 2048 frames, drew {}",
        state.drawn_timeline_frames
    );
    let (starts, total) = panel::cumulative_starts_ms(&clip(&world));
    assert_eq!(starts.len(), 2048);
    assert_eq!(total, 204_800);
}

#[test]
fn sprite_clip_autosave_and_save_all_round_trip() {
    let (mut world, root) = fixture();
    crate::doc_autosave::install(&mut world);
    walk(&mut world);

    // Unsaved edits appear in both doc_autosave and the Save All dialog list.
    let dirty_keys = crate::doc_autosave::dirty_documents(&world);
    assert!(
        dirty_keys.iter().any(|k| k.kind == "sprite_clip"),
        "dirty sprite clip must be reported by doc_autosave: {dirty_keys:?}"
    );
    let dialog_docs = crate::save_all_dialog::dirty_documents(&world);
    let clip_row = dialog_docs
        .iter()
        .find(|d| d.kind == "sprite_clip")
        .expect("sprite_clip row in Save All dialog");
    assert!(clip_row.can_save, "sprite clip row must be savable: {clip_row:?}");

    // Snapshot & restore recovers the unsaved clip in a fresh world.
    let snapshots = crate::doc_autosave::take_snapshots(&world);
    assert!(
        snapshots.iter().any(|s| s.key.kind == "sprite_clip"),
        "autosave snapshot must include sprite_clip"
    );
    crate::doc_autosave::write_docs(&root, &snapshots).expect("write autosave docs");
    let candidates = crate::doc_autosave::doc_recovery_candidates(&root);
    assert!(
        candidates.iter().any(|c| c.key().kind == "sprite_clip"),
        "sprite_clip recovery candidate missing: {candidates:?}"
    );

    let mut fresh = World::new();
    fresh.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    fresh.insert_resource(UndoStack::new());
    crate::doc_autosave::install(&mut fresh);
    let offers = crate::doc_autosave::RecoveryOffers {
        project_root: Some(root.clone()),
        levels: Vec::new(),
        docs: candidates,
        revision: 1,
    };
    fresh.insert_resource(offers);
    let outcome = crate::doc_autosave::restore(&mut fresh, &[]);
    assert!(
        outcome.failed.is_empty() && outcome.done.len() == 1,
        "restore outcome unexpected: {outcome:?}"
    );
    let restored = fresh
        .resource::<SpriteClipEditor>()
        .doc()
        .expect("restored active clip");
    assert_eq!(restored.clip.frames.len(), 4);
    assert_eq!(restored.clip.frames[2].duration_ms, 300);
    assert!(
        restored.dirty(),
        "restored clip stays dirty until explicitly saved"
    );

    // Save All saves the clip to disk and clears dirty.
    let ids = vec![clip_row.id.clone()];
    let save_outcome = crate::save_all_dialog::save_documents(&mut world, &ids);
    assert!(
        save_outcome.failed.is_empty() && save_outcome.saved.len() == 1,
        "Save All must write the dirty sprite clip: {save_outcome:?}"
    );
    assert!(root.join(REL).is_file(), "clip file written by Save All");
    assert!(
        crate::doc_autosave::dirty_documents(&world)
            .iter()
            .all(|k| k.kind != "sprite_clip"),
        "sprite clip is clean after Save All"
    );
}

/// Finds the screen-space center of the first AccessKit node whose label starts with `prefix`.
fn node_center(update: &egui::accesskit::TreeUpdate, prefix: &str) -> egui::Pos2 {
    let (_, node) = update
        .nodes
        .iter()
        .find(|(_, n)| n.label().is_some_and(|l| l.starts_with(prefix)))
        .unwrap_or_else(|| {
            let labels: Vec<_> = update.nodes.iter().filter_map(|(_, n)| n.label()).collect();
            panic!("no AccessKit node starting with {prefix:?}; found: {labels:?}")
        });
    let b = node.bounds().expect("node has bounds");
    egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
}

fn pointer_click(ctx: &egui::Context, world: &mut World, pos: egui::Pos2) -> egui::accesskit::TreeUpdate {
    let _ = draw_panel_frame(
        ctx,
        world,
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        1.0 / 60.0,
    );
    draw_panel_frame(
        ctx,
        world,
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        1.0 / 60.0,
    )
    .expect("accesskit update")
}

#[test]
fn sprite_clip_panel_pointer_grid_reorder_retime_and_assign() {
    let (mut world, _root) = fixture();
    walk(&mut world);
    let sprite_entity = world.spawn(Sprite::default()).id();
    world
        .get_resource_or_insert_with(crate::selection::Selection::default)
        .select(sprite_entity, crate::selection::SelectMode::Replace);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let update = draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0).expect("initial tree");

    // 1. Clicking a sheet grid cell appends a frame in one undo step.
    let undo0 = depth(&world);
    let cell_pos = node_center(&update, "Add sheet cell column 2, row 0");
    let update = pointer_click(&ctx, &mut world, cell_pos);
    assert_eq!(clip(&world).frames.len(), 5);
    assert_eq!(clip(&world).frames[4], ClipFrame::new(2, 0, DEFAULT_FRAME_MS));
    assert_eq!(depth(&world), undo0 + 1);

    // 2. Dragging timeline frame 1's right-edge handle retimes it and coalesces into one undo step.
    let undo1 = depth(&world);
    let handle_pos = node_center(&update, "Drag to retime frame 1");
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![
            egui::Event::PointerMoved(handle_pos),
            egui::Event::PointerButton {
                pos: handle_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        1.0 / 60.0,
    );
    for dx in [24.0_f32, 48.0, 80.0] {
        let p = egui::pos2(handle_pos.x + dx, handle_pos.y);
        let _ = draw_panel_frame(&ctx, &mut world, vec![egui::Event::PointerMoved(p)], 1.0 / 60.0);
    }
    let release_pos = egui::pos2(handle_pos.x + 80.0, handle_pos.y);
    let update = draw_panel_frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: release_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        1.0 / 60.0,
    )
    .expect("after retime");
    assert!(
        clip(&world).frames[0].duration_ms > 100,
        "timeline drag must increase frame 0 duration (handle_pos={handle_pos:?}), got {}",
        clip(&world).frames[0].duration_ms
    );
    assert_eq!(
        depth(&world),
        undo1 + 1,
        "multi-frame timeline drag must coalesce into one undo step"
    );

    // 3. Dragging frame 1's chip onto frame 2's chip reorders them in one undo step.
    let undo2 = depth(&world);
    let before_f0 = clip(&world).frames[0];
    let chip1 = node_center(&update, "Frame 1,");
    let chip2 = node_center(&update, "Frame 2,");
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![
            egui::Event::PointerMoved(chip1),
            egui::Event::PointerButton {
                pos: chip1,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        1.0 / 60.0,
    );
    let _ = draw_panel_frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(chip2)],
        1.0 / 60.0,
    );
    let update = draw_panel_frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerButton {
            pos: chip2,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        1.0 / 60.0,
    )
    .expect("after reorder");
    assert_eq!(clip(&world).frames[1], before_f0, "frame 0 moved to index 1");
    assert_eq!(depth(&world), undo2 + 1);

    // 4. Clicking "Assign to selected" puts SpriteClipPlayer on the selected Sprite entity.
    let undo3 = depth(&world);
    let assign_pos = node_center(&update, "Assign to selected");
    let _ = pointer_click(&ctx, &mut world, assign_pos);
    let player = world
        .get::<SpriteClipPlayer>(sprite_entity)
        .expect("SpriteClipPlayer assigned to selected entity");
    assert_eq!(player.clip_path, REL);
    assert_eq!(depth(&world), undo3 + 1);
}
