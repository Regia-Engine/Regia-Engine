// SPDX-License-Identifier: MPL-2.0
//! The editor's 2D scene view through the agent methods (`docs/specs/86-2d-toolkit.md` §§ 17.1–17.5,
//! 17.8): the 2D layout, alpha-tested picking that `world.pick` and a click agree on, the 2D gizmo
//! drag with pixel snap, the 2D snap switches, the view state, and Play/Stop. Headless; the two
//! screenshot checks render on a headless GPU adapter (lavapipe or WARP).

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{UVec2, Vec3};
use regia_editor::command::UndoStack;
use regia_editor::pie::{PieRequest, PieSession, PieStatus, PlayOptions, apply_request, sync_status};
use regia_editor::selection::{SelectMode, Selection};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

const ATLAS: &str = "scene_view_test";

/// A 16×16 atlas with two sprites: `half` (left half opaque red, right half transparent) and
/// `solid` (opaque blue).
fn atlas() -> regia_2d::SpriteAtlas {
    let (w, h) = (32u32, 16u32);
    let mut rgba8 = Vec::with_capacity((w * h * 4) as usize);
    for _y in 0..h {
        for x in 0..w {
            let texel: [u8; 4] = match x {
                0..8 => [230, 20, 20, 255],
                8..16 => [0, 0, 0, 0],
                _ => [20, 30, 230, 255],
            };
            rgba8.extend_from_slice(&texel);
        }
    }
    let mut atlas = regia_2d::SpriteAtlas::single(
        "half",
        regia_2d::RgbaImage {
            width: w,
            height: h,
            rgba8,
        },
    );
    atlas.sprites[0].rect = [0, 0, 16, 16];
    atlas.sprites[0].source_size = [16, 16];
    let mut solid = atlas.sprites[0].clone();
    solid.name = "solid".into();
    solid.rect = [16, 0, 16, 16];
    atlas.sprites.push(solid);
    atlas
}

fn register_2d(app: &mut App) {
    app.register_type::<regia_2d::Sprite>()
        .register_type::<regia_2d::SpriteSource>()
        .register_type::<regia_framework::camera::ortho::Camera2d>();
}

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>()
        .init_resource::<regia_editor::pie::PieRequests>()
        .init_resource::<PieStatus>();
    register_2d(&mut app);
    regia_editor::mesh_source::register_level_types(app.world_mut());
    let mut assets = regia_2d::SpriteAssets::default();
    assets.insert_atlas(ATLAS, atlas());
    app.insert_resource(assets);
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn try_call(app: &mut App, name: &str, params: &Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let extension = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .clone();
    let (_, handler) = extension
        .method(name)
        .unwrap_or_else(|| panic!("{name} is not registered"));
    handler(app.world_mut(), params)
}

/// `world.pick` is a runtime method: dispatched through the agent's router, which consults the
/// editor's 2D pick hook for `view: "2d"`.
fn world_pick(app: &mut App, params: &Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match regia_agent::call_local(app.world_mut(), "world.pick", params.clone(), None) {
        regia_agent::LocalReply::Done(result) => result,
        regia_agent::LocalReply::Pending(_) => panic!("world.pick answered later"),
    }
}

fn call(app: &mut App, name: &str, params: &Value) -> Value {
    try_call(app, name, params).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn code(result: Result<Value, regia_agent::protocol::RpcError>) -> String {
    match result {
        Ok(value) => panic!("expected an error, got {value}"),
        Err(err) => err
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or_default()
            .to_string(),
    }
}

/// Opens a fresh project; `two_d` adds a `[game2d]` table (pixel art, 1 pixel per unit) and
/// opens the project again, as a user reopening a 2D project would.
fn open_project(app: &mut App, name: &str, two_d: bool) -> std::path::PathBuf {
    let parent = regia_test_utils::unique_temp_dir(name);
    regia_editor::project::set_recent_file_for_tests(parent.join("recents.txt"));
    regia_editor::project::create_and_open(app.world_mut(), name, &parent, "blank").expect("project");
    let root = app
        .world()
        .get_resource::<regia_editor::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .expect("project root");
    if two_d {
        call(
            app,
            "editor.project2d_set",
            &json!({ "pixel_art": true, "pixels_per_unit": 1.0, "virtual_resolution": [160, 90] }),
        );
        regia_editor::project::open_project(app.world_mut(), &root).expect("reopen");
    }
    root
}

fn spawn_sprite(app: &mut App, sprite: &str, at: Vec3) -> Entity {
    let mut s = regia_2d::Sprite::named(ATLAS, sprite);
    s.anchor = Some([0.5, 0.5]);
    let entity = app.world_mut().spawn((s, Transform::from_translation(at))).id();
    app.update();
    entity
}

/// Two overlapping sprites at the origin: `front` (z 1, right half transparent) over `back`.
fn overlap(app: &mut App) -> (Entity, Entity) {
    let back = spawn_sprite(app, "solid", Vec3::new(0.0, 0.0, 0.0));
    let front = spawn_sprite(app, "half", Vec3::new(0.0, 0.0, 1.0));
    (front, back)
}

fn bits(value: &Value) -> Option<u64> {
    value["entity"].as_u64()
}

#[test]
fn a_2d_project_opens_in_the_2d_layout_and_set_viewport_switches_a_3d_project() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-open", true);
    let view = call(&mut app, "editor.view2d_get", &json!({}));
    assert_eq!(view["layout"], "2d", "{view}");

    let mut app = edit_app();
    open_project(&mut app, "view2d-switch", false);
    let view = call(&mut app, "editor.view2d_get", &json!({}));
    assert_eq!(view["layout"], "3d", "{view}");
    let out = call(&mut app, "editor.set_viewport", &json!({ "layout": "2d" }));
    assert_eq!(out["view"], "2d", "{out}");
    let view = call(&mut app, "editor.view2d_get", &json!({}));
    assert_eq!(view["layout"], "2d", "{view}");
    // Back to 3D: View ▸ 3D layout.
    let out = call(&mut app, "editor.set_viewport", &json!({ "layout": "3d" }));
    assert_eq!(out["view"], "3d", "{out}");
}

#[test]
fn world_pick_and_a_click_pick_the_same_entity_through_transparent_texels() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-pick", true);
    let (front, back) = overlap(&mut app);
    call(
        &mut app,
        "editor.view2d_set",
        &json!({ "center": [0.0, 0.0], "zoom": 4.0, "pane": [320, 180] }),
    );
    // The left half of `front` is opaque, its right half transparent.
    let left = world_pick(&mut app, &json!({ "view": "2d", "point": [-4.0, 0.0] })).expect("pick");
    assert_eq!(bits(&left), Some(front.to_bits()), "{left}");
    let right = world_pick(&mut app, &json!({ "view": "2d", "point": [4.0, 0.0] })).expect("pick");
    assert_eq!(
        bits(&right),
        Some(back.to_bits()),
        "transparent texels pick through: {right}"
    );
    // Pane pixels: the pane centre is world (0, 0) and 4 pixels per unit, so x 144 is world -4.
    let screen = world_pick(&mut app, &json!({ "view": "2d", "screen": [144.0, 90.0] })).expect("pick");
    assert_eq!(bits(&screen), Some(front.to_bits()), "{screen}");
    // A click at the same pane pixel selects the same entity.
    let click = call(
        &mut app,
        "editor.pick",
        &json!({ "x": 144.0, "y": 90.0, "select": true }),
    );
    assert_eq!(bits(&click), Some(front.to_bits()), "{click}");
    assert_eq!(app.world().resource::<Selection>().primary(), Some(front));
}

#[test]
fn a_repeated_click_cycles_and_a_locked_entity_is_not_pickable() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-cycle", true);
    let (front, back) = overlap(&mut app);
    call(
        &mut app,
        "editor.view2d_set",
        &json!({ "center": [0.0, 0.0], "zoom": 4.0, "pane": [320, 180] }),
    );
    let first = call(
        &mut app,
        "editor.pick",
        &json!({ "x": 144.0, "y": 90.0, "select": true }),
    );
    let second = call(
        &mut app,
        "editor.pick",
        &json!({ "x": 144.0, "y": 90.0, "select": true }),
    );
    let third = call(
        &mut app,
        "editor.pick",
        &json!({ "x": 144.0, "y": 90.0, "select": true }),
    );
    assert_eq!(bits(&first), Some(front.to_bits()));
    assert_eq!(
        bits(&second),
        Some(back.to_bits()),
        "the repeated click cycles: {second}"
    );
    assert_eq!(bits(&third), Some(front.to_bits()), "and wraps: {third}");

    app.world_mut()
        .entity_mut(front)
        .insert(regia_editor::viewport_ops::EditorLocked);
    let locked = world_pick(&mut app, &json!({ "view": "2d", "point": [-4.0, 0.0] })).expect("pick");
    assert_eq!(
        bits(&locked),
        Some(back.to_bits()),
        "a locked entity is skipped: {locked}"
    );

    // Box select over both sprites selects the unlocked one.
    let boxed = call(
        &mut app,
        "editor.pick",
        &json!({ "x": 100.0, "y": 50.0, "box": [220.0, 130.0], "select": true }),
    );
    let selected = app.world().resource::<Selection>().entities().to_vec();
    assert_eq!(selected, vec![back], "{boxed}");
}

#[test]
fn a_2d_gizmo_drag_moves_by_whole_pixels_in_one_undo_step_and_refuses_z() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-drag", true);
    let sprite = spawn_sprite(&mut app, "solid", Vec3::new(10.0, 5.0, 0.0));
    app.world_mut()
        .resource_mut::<Selection>()
        .select(sprite, SelectMode::Replace);
    let snap = call(&mut app, "editor.set_snap", &json!({}));
    assert_eq!(
        snap["pixel"], true,
        "pixel snap is on in a pixel-art project: {snap}"
    );
    let before = app.world().resource::<UndoStack>().undo_depth();
    let out = call(
        &mut app,
        "editor.gizmo_drag",
        &json!({ "entities": [sprite.to_bits()], "axis": "x", "translate": [3.4, 2.0] }),
    );
    let t = app.world().get::<Transform>(sprite).copied().expect("transform");
    assert_eq!(
        t.translation,
        Vec3::new(13.0, 5.0, 0.0),
        "x only, whole pixels: {out}"
    );
    let after = app.world().resource::<UndoStack>().undo_depth();
    assert_eq!(after, before + 1, "one undo entry");

    let z = try_call(
        &mut app,
        "editor.gizmo_drag",
        &json!({ "entities": [sprite.to_bits()], "translate": [0.0, 0.0, 1.0] }),
    );
    assert_eq!(code(z), "mode2d_axis_locked");
    let tilt = try_call(
        &mut app,
        "editor.gizmo_drag",
        &json!({ "entities": [sprite.to_bits()], "rotate_deg": [10.0, 0.0, 0.0] }),
    );
    assert_eq!(code(tilt), "mode2d_axis_locked");
}

#[test]
fn a_2d_rect_handle_drag_resizes_the_sprite_in_one_undo_step() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-rect", true);
    let sprite = spawn_sprite(&mut app, "solid", Vec3::new(10.0, 5.0, 0.0));
    let at = |app: &mut App, id: &str| -> [f64; 2] {
        let out = call(
            app,
            "editor.handle2d_list",
            &json!({ "entity": sprite.to_bits() }),
        );
        assert_eq!(out["kinds"], json!(["rect"]), "{out}");
        let handles = out["handles"].as_array().expect("handles");
        assert_eq!(handles.len(), 8, "{out}");
        let handle = handles.iter().find(|h| h["id"] == id).expect("handle");
        [0, 1].map(|i| handle["at"][i].as_f64().expect("number"))
    };
    let (left, right) = (at(&mut app, "rect_left"), at(&mut app, "rect_right"));
    let before = app.world().resource::<UndoStack>().undo_depth();
    let drag =
        json!({ "entity": sprite.to_bits(), "kind": "rect", "handle": "rect_right", "delta": [4.0, 0.0] });
    call(&mut app, "editor.handle2d_drag", &drag);
    app.update();
    assert_eq!(at(&mut app, "rect_right"), [right[0] + 4.0, right[1]]);
    assert_eq!(at(&mut app, "rect_left"), left, "the opposite edge stays put");
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), before + 1);

    let unknown =
        json!({ "entity": sprite.to_bits(), "kind": "ring", "handle": "rect_right", "delta": [1.0, 0.0] });
    assert_eq!(
        code(try_call(&mut app, "editor.handle2d_drag", &unknown)),
        "handle2d_unknown_kind"
    );
    let deep = json!({ "entity": sprite.to_bits(), "kind": "rect", "handle": "rect_right", "delta": [1.0, 0.0, 1.0] });
    assert_eq!(
        code(try_call(&mut app, "editor.handle2d_drag", &deep)),
        "mode2d_axis_locked"
    );
}

fn png_pixels(root: &std::path::Path, relative: &str) -> image::RgbaImage {
    image::open(root.join(relative)).expect("png").to_rgba8()
}

fn uniform(image: &image::RgbaImage) -> bool {
    let first = image.get_pixel(0, 0);
    image.pixels().all(|p| p == first)
}

fn no_game(_: &mut App) {}
fn no_hook(_: &mut World) {}

#[test]
fn play_screenshots_the_game_camera_and_stop_restores_the_edit_view_and_selection() {
    let mut app = edit_app();
    let root = open_project(&mut app, "view2d-play", true);
    let (front, _) = overlap(&mut app);
    app.world_mut().spawn((
        regia_framework::camera::ortho::Camera2d {
            pixels_per_unit: 1.0,
            pixel_perfect: Some(UVec2::new(160, 90)),
            clear: Some([0.1, 0.1, 0.1, 1.0]),
            ..Default::default()
        },
        Transform::from_translation(Vec3::new(20.0, 0.0, 0.0)),
    ));
    app.update();
    app.world_mut()
        .resource_mut::<Selection>()
        .select(front, SelectMode::Replace);
    call(
        &mut app,
        "editor.view2d_set",
        &json!({ "center": [3.0, 2.0], "zoom": 2.0, "pane": [320, 180] }),
    );
    let edit = call(&mut app, "editor.screenshot", &json!({ "name": "edit.png" }));
    let edit_px = png_pixels(&root, edit["path"].as_str().expect("path"));
    assert!(!uniform(&edit_px), "the edit view draws the sprites");

    let game = regia_editor::pie::CurrentGame {
        exports: regia_editor::GameExports {
            register: register_2d_game,
            on_unload: no_hook,
            on_load: no_hook,
        },
        generation: 1,
        package: "scene_view_game".to_owned(),
    };
    let _ = no_game;
    let mut slot: Option<PieSession> = None;
    let line = apply_request(
        app.world_mut(),
        &mut slot,
        PieRequest::PlayWith(PlayOptions::default()),
        Some(game),
    );
    let session = slot
        .as_mut()
        .unwrap_or_else(|| panic!("play did not start: {line}"));
    session
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
    session.app.update();
    sync_status(app.world_mut(), slot.as_ref());
    let play = call(&mut app, "editor.screenshot", &json!({ "name": "play.png" }));
    let play_px = png_pixels(&root, play["path"].as_str().expect("path"));
    assert!(!uniform(&play_px), "the game camera sees the sprites");
    assert_ne!(
        play_px.as_raw(),
        edit_px.as_raw(),
        "play draws through the game camera"
    );

    // Play moved the view and cleared the selection; Stop puts both back.
    app.world_mut().resource_mut::<Selection>().clear();
    let _ = apply_request(app.world_mut(), &mut slot, PieRequest::Stop, None);
    sync_status(app.world_mut(), slot.as_ref());
    let view = call(&mut app, "editor.view2d_get", &json!({}));
    assert_eq!(view["center"], json!([3.0, 2.0]), "{view}");
    assert_eq!(view["zoom"], json!(2.0), "{view}");
    assert_eq!(app.world().resource::<Selection>().primary(), Some(front));
}

fn register_2d_game(app: &mut App) {
    register_2d(app);
}

#[test]
fn view2d_get_and_set_round_trip_and_refuse_bad_input() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-state", false);
    // A 2D-only parameter in the 3D view.
    assert_eq!(
        code(try_call(&mut app, "editor.view2d_set", &json!({ "zoom": 2.0 }))),
        "mode2d_not_2d_view"
    );
    assert_eq!(
        code(try_call(
            &mut app,
            "editor.gizmo_drag",
            &json!({ "entities": [], "axis": "x", "translate": [1.0, 0.0, 0.0] })
        )),
        "mode2d_not_2d_view"
    );
    call(&mut app, "editor.set_viewport", &json!({ "layout": "2d" }));
    let set = call(
        &mut app,
        "editor.view2d_set",
        &json!({ "center": [12.5, -4.0], "zoom": 3.0 }),
    );
    let get = call(&mut app, "editor.view2d_get", &json!({}));
    assert_eq!(get["center"], json!([12.5, -4.0]), "{set} {get}");
    assert_eq!(get["zoom"], json!(3.0));
    assert_eq!(get["integer_zoom"], true);
    assert!(get.get("virtual_frame").is_some(), "{get}");
    assert_eq!(get["tile_mode"], false);
    call(&mut app, "editor.view2d_set", &json!({ "zoom": 2.5 }));
    let get = call(&mut app, "editor.view2d_get", &json!({}));
    assert_eq!(get["integer_zoom"], false, "free zoom: {get}");
    for zoom in [0.0, -1.0, 1.0e9] {
        assert_eq!(
            code(try_call(&mut app, "editor.view2d_set", &json!({ "zoom": zoom }))),
            "mode2d_bad_zoom",
            "zoom {zoom}"
        );
    }
}

#[test]
fn the_rect_handles_are_listed_and_a_drag_resizes_the_sprite_in_one_undo_step() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-handles", true);
    let sprite = spawn_sprite(&mut app, "solid", Vec3::ZERO);
    let listed = call(
        &mut app,
        "editor.handle2d_list",
        &json!({ "entity": sprite.to_bits() }),
    );
    assert_eq!(listed["kinds"], json!(["rect"]), "{listed}");
    let handles = listed["handles"].as_array().expect("handles");
    assert_eq!(handles.len(), 8, "four edges and four corners: {listed}");
    let right = handles
        .iter()
        .find(|h| h["id"] == "rect_right")
        .expect("rect_right");
    assert_eq!(
        right["at"],
        json!([8.0, 0.0]),
        "a 16 px sprite around the origin: {listed}"
    );

    let before = app.world().resource::<UndoStack>().undo_depth();
    let drag =
        json!({ "entity": sprite.to_bits(), "kind": "rect", "handle": "rect_right", "delta": [4.0, 0.0] });
    let out = call(&mut app, "editor.handle2d_drag", &drag);
    assert_eq!(out["size"], json!([20.0, 16.0]), "{out}");
    assert_eq!(
        out["translation"],
        json!([2.0, 0.0, 0.0]),
        "the left edge stays: {out}"
    );
    let after = app.world().resource::<UndoStack>().undo_depth();
    assert_eq!(after, before + 1, "one undo entry");

    let z = json!({ "entity": sprite.to_bits(), "kind": "rect", "handle": "rect_right", "delta": [0.0, 0.0, 1.0] });
    assert_eq!(
        code(try_call(&mut app, "editor.handle2d_drag", &z)),
        "mode2d_axis_locked"
    );
    let unknown =
        json!({ "entity": sprite.to_bits(), "kind": "light", "handle": "radius", "delta": [1.0, 0.0] });
    assert_eq!(
        code(try_call(&mut app, "editor.handle2d_drag", &unknown)),
        "handle2d_unknown_kind"
    );
}

#[test]
fn set_snap_reports_the_2d_snaps() {
    let mut app = edit_app();
    open_project(&mut app, "view2d-snap", false);
    let out = call(
        &mut app,
        "editor.set_snap",
        &json!({ "pixel": false, "grid2d": true, "rotation2d_deg": 45.0 }),
    );
    assert_eq!(out["pixel"], false, "{out}");
    assert_eq!(out["grid2d"], true, "{out}");
    assert_eq!(out["rotation2d_deg"], json!(45.0), "{out}");
    let again = call(&mut app, "editor.set_snap", &json!({}));
    assert_eq!(again["rotation2d_deg"], json!(45.0), "{again}");
}
