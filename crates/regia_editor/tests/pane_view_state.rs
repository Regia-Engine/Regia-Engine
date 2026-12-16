// SPDX-License-Identifier: MPL-2.0
//! Foundation F2 tests (NAV-02 and VPD-02):
//! - NAV-02: reopening a level restores every pane's layout, active pane, view kind, camera pose,
//!   orthographic zoom and per-pane field of view from per-user view state (`.regia/editor_view.ron`),
//!   without touching the level file or the undo stack.
//! - VPD-02: quality preset, show flags and view mode belong to each pane (not the whole viewport),
//!   two panes show different view modes and show flags at once, resetting one pane leaves the other
//!   alone, the toolbar edits the focused pane, and per-pane display state persists with NAV-02.

use std::path::Path;

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_editor::agent_ext::EditorProject;
use regia_editor::command::UndoStack;
use regia_editor::level_io::OpenLevel;
use regia_editor::selection::Selection;
use regia_editor::view_state::{self, ViewStateDoc, view_state_path};
use regia_editor::viewport::{EditorCamera, ViewportPanelState, ViewportSettings, viewport_panel};
use regia_editor::views::{PaneSplit, ViewKind, ViewMode, ViewportLayout, ViewportQuality};
use regia_scene::prelude::LevelId;
use serde_json::{Value, json};

/// Serializes the tests that open their own headless device: concurrent device create-and-drop in one
/// process live-locks some drivers (ADR-1439).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn call(world: &mut World, method: &str, params: Value) -> Value {
    let (_, handler) = world
        .resource::<AgentExtension>()
        .method(method)
        .unwrap_or_else(|| panic!("missing method {method}"));
    handler(world, &params).unwrap_or_else(|err| panic!("{method} failed: {err:?}"))
}

fn editor_world(root: &Path, level_rel: &str) -> World {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    world.insert_resource(EditorProject {
        root: Some(root.to_path_buf()),
    });
    world.insert_resource(OpenLevel {
        id: LevelId(Guid::new_random()),
        path: Some(root.join(level_rel)),
    });
    let mut undo = UndoStack::new();
    undo.mark_saved();
    world.insert_resource(undo);
    world.insert_resource(Selection::default());
    world.insert_resource(EditorCamera::default());
    world.insert_resource(ViewportLayout::default());
    world
}

/// NAV-02: reopening a level restores the pane layout, each pane's view kind, camera pose,
/// orthographic zoom and per-pane field of view from `.regia/editor_view.ron`, leaving the
/// level file and undo stack untouched.
#[test]
fn nav_02_level_reopen_restores_every_pane_layout_kind_camera_zoom_and_fov() {
    let root = regia_test_utils::unique_temp_dir("nav-02-pane-view-state");
    let level_rel = "assets/maps/arena.level.ron";
    let level_path = root.join(level_rel);
    std::fs::create_dir_all(level_path.parent().expect("parent")).expect("create level dir");
    let sentinel = "// untouched level sentinel\n";
    std::fs::write(&level_path, sentinel).expect("write level sentinel");

    // Session 1: configure layout, active pane, view kinds, cameras, ortho zooms and per-pane FOVs.
    {
        let mut world = editor_world(&root, level_rel);
        view_state::tick(&mut world);

        call(
            &mut world,
            "editor.viewport_layout",
            json!({
                "preset": "one_large_two",
                "kinds": [null, "bottom", "back"]
            }),
        );
        {
            let mut cam = world.resource_mut::<EditorCamera>();
            cam.target = Vec3::new(3.5, 1.25, -4.0);
            cam.distance = 14.5;
            cam.yaw = 1.1;
            cam.pitch = -0.35;
            cam.speed = 12.0;
            cam.fov_deg = 78.0;
        }
        {
            let mut layout = world.resource_mut::<ViewportLayout>();
            layout.active = 2;
            layout.panes[1].camera.target = Vec3::new(9.0, 0.0, -6.0);
            layout.panes[1].camera.distance = 45.0;
            layout.panes[1].camera.fov_deg = 50.0;
            layout.panes[2].camera.target = Vec3::new(-2.0, 5.0, 1.0);
            layout.panes[2].camera.distance = 12.5;
            layout.panes[2].camera.fov_deg = 68.0;
            layout.panes[3].kind = ViewKind::OppositeSide;
            layout.panes[3].camera.target = Vec3::new(1.0, 2.0, 3.0);
            layout.panes[3].camera.distance = 33.0;
            layout.panes[3].camera.fov_deg = 55.0;
        }
        view_state::flush(&mut world);

        // View state edits stay off the undo stack and never touch the level file.
        assert!(!world.resource::<UndoStack>().is_dirty());
        assert!(world.resource::<UndoStack>().undo_descriptions().is_empty());
        assert_eq!(
            std::fs::read_to_string(&level_path).expect("level"),
            sentinel,
            "view state must not be written into the level file"
        );
        assert!(view_state_path(&root).exists(), "saved in .regia/editor_view.ron");
    }

    // Session 2: fresh editor world with default layout/cameras reopens the same level.
    {
        let mut world = editor_world(&root, level_rel);
        view_state::tick(&mut world);

        let layout = world.resource::<ViewportLayout>();
        assert_eq!(
            layout.layout_name(),
            "one_large_two",
            "pane layout must be restored"
        );
        assert_eq!(layout.active, 2, "active pane must be restored");
        assert_eq!(layout.panes[0].kind, ViewKind::Perspective);
        assert_eq!(layout.panes[1].kind, ViewKind::Bottom, "pane 1 kind restored");
        assert_eq!(layout.panes[2].kind, ViewKind::Back, "pane 2 kind restored");
        assert_eq!(
            layout.panes[3].kind,
            ViewKind::OppositeSide,
            "pane 3 kind restored"
        );

        let main_cam = world.resource::<EditorCamera>();
        assert_eq!(main_cam.target, Vec3::new(3.5, 1.25, -4.0));
        assert_eq!(main_cam.distance, 14.5);
        assert_eq!(main_cam.yaw, 1.1);
        assert_eq!(main_cam.pitch, -0.35);
        assert_eq!(main_cam.speed, 12.0);
        assert_eq!(main_cam.fov_deg, 78.0);

        assert_eq!(layout.panes[1].camera.target, Vec3::new(9.0, 0.0, -6.0));
        assert_eq!(layout.panes[1].camera.distance, 45.0);
        assert_eq!(layout.panes[1].camera.fov_deg, 50.0);

        assert_eq!(layout.panes[2].camera.target, Vec3::new(-2.0, 5.0, 1.0));
        assert_eq!(layout.panes[2].camera.distance, 12.5);
        assert_eq!(layout.panes[2].camera.fov_deg, 68.0);

        assert_eq!(layout.panes[3].camera.target, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(layout.panes[3].camera.distance, 33.0);
        assert_eq!(layout.panes[3].camera.fov_deg, 55.0);

        // Agent view_state surface exposes layout, active pane and all four panes.
        let state = call(&mut world, "editor.view_state", json!({}));
        let level_json = &state["levels"][level_rel];
        assert_eq!(level_json["layout"], json!("one_large_two"));
        assert_eq!(level_json["active_pane"], json!(2));
        let panes = level_json["panes"].as_array().expect("panes array");
        assert_eq!(panes.len(), 4, "all four panes reported: {level_json}");
        assert!(!world.resource::<UndoStack>().is_dirty());
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// VPD-02: quality preset, show flags and view mode belong to each pane (not the viewport as a
/// whole), two panes can show different settings at once, resetting one pane does not affect the
/// other, and per-pane display state persists with NAV-02.
#[test]
fn vpd_02_per_pane_quality_show_flags_view_mode_and_persistence() {
    let root = regia_test_utils::unique_temp_dir("vpd-02-pane-display");
    let level_rel = "assets/maps/studio.level.ron";
    std::fs::create_dir_all(root.join("assets/maps")).expect("maps dir");

    // Session 1: set distinct view_mode, quality and show flags on pane 0 and pane 1.
    {
        let mut world = editor_world(&root, level_rel);
        view_state::tick(&mut world);

        call(
            &mut world,
            "editor.viewport_layout",
            json!({ "preset": "side_by_side" }),
        );
        call(
            &mut world,
            "editor.set_viewport",
            json!({
                "pane": 0,
                "view_mode": "unlit",
                "quality": "game",
                "grid": false,
                "colliders": true,
                "stats": true
            }),
        );
        call(
            &mut world,
            "editor.set_viewport",
            json!({
                "pane": 1,
                "view_mode": "wireframe_only",
                "quality": "desktop_low",
                "grid": true,
                "colliders": false,
                "post_volumes": true
            }),
        );

        // Both panes keep their own quality, show flags and view mode simultaneously.
        let p0 = call(&mut world, "editor.set_viewport", json!({ "pane": 0 }));
        let p1 = call(&mut world, "editor.set_viewport", json!({ "pane": 1 }));
        assert_eq!(p0["view_mode"], json!("unlit"), "pane 0 view_mode: {p0}");
        assert_eq!(p0["quality"], json!("game"), "pane 0 quality: {p0}");
        assert_eq!(p0["grid"], json!(false), "pane 0 grid: {p0}");
        assert_eq!(p0["colliders"], json!(true), "pane 0 colliders: {p0}");
        assert_eq!(p0["stats"], json!(true), "pane 0 stats: {p0}");
        assert_eq!(p0["post_volumes"], json!(false), "pane 0 post_volumes: {p0}");

        assert_eq!(p1["view_mode"], json!("wireframe_only"), "pane 1 view_mode: {p1}");
        assert_eq!(p1["quality"], json!("desktop_low"), "pane 1 quality: {p1}");
        assert_eq!(p1["grid"], json!(true), "pane 1 grid: {p1}");
        assert_eq!(p1["colliders"], json!(false), "pane 1 colliders: {p1}");
        assert_eq!(p1["stats"], json!(false), "pane 1 stats: {p1}");
        assert_eq!(p1["post_volumes"], json!(true), "pane 1 post_volumes: {p1}");

        let layout = world.resource::<ViewportLayout>();
        assert_eq!(layout.display(0).view_mode, ViewMode::Unlit);
        assert_eq!(layout.display(1).view_mode, ViewMode::Wireframe);
        let show0 = layout.pane_show(0);
        let show1 = layout.pane_show(1);
        assert!(!show0.grid && show0.colliders && show0.stats && !show0.post_volumes);
        assert!(show1.grid && !show1.colliders && !show1.stats && show1.post_volumes);

        // Resetting quality/show_flags on pane 2 leaves panes 0 and 1 untouched.
        call(
            &mut world,
            "editor.set_viewport",
            json!({ "pane": 2, "quality": "mobile_low", "navigation": true }),
        );
        call(
            &mut world,
            "editor.viewport_badges",
            json!({ "pane": 2, "reset": "all" }),
        );
        let p0_after = call(&mut world, "editor.set_viewport", json!({ "pane": 0 }));
        assert_eq!(p0_after["quality"], json!("game"));
        assert_eq!(p0_after["colliders"], json!(true));
        let p1_after = call(&mut world, "editor.set_viewport", json!({ "pane": 1 }));
        assert_eq!(p1_after["quality"], json!("desktop_low"));
        assert_eq!(p1_after["post_volumes"], json!(true));

        view_state::flush(&mut world);
        assert!(!world.resource::<UndoStack>().is_dirty());
    }

    // Session 2: reopening the level restores each pane's view mode, quality and show flags.
    {
        let mut world = editor_world(&root, level_rel);
        view_state::tick(&mut world);

        let p0 = call(&mut world, "editor.set_viewport", json!({ "pane": 0 }));
        let p1 = call(&mut world, "editor.set_viewport", json!({ "pane": 1 }));
        assert_eq!(p0["view_mode"], json!("unlit"));
        assert_eq!(p0["quality"], json!("game"));
        assert_eq!(p0["grid"], json!(false));
        assert_eq!(p0["colliders"], json!(true));
        assert_eq!(p0["stats"], json!(true));
        assert_eq!(p0["post_volumes"], json!(false));

        assert_eq!(p1["view_mode"], json!("wireframe_only"));
        assert_eq!(p1["quality"], json!("desktop_low"));
        assert_eq!(p1["grid"], json!(true));
        assert_eq!(p1["colliders"], json!(false));
        assert_eq!(p1["stats"], json!(false));
        assert_eq!(p1["post_volumes"], json!(true));
    }

    let _ = std::fs::remove_dir_all(&root);
}

fn accesskit_label(node: &egui::accesskit::Node) -> Option<String> {
    node.label()
        .map(str::to_owned)
        .or_else(|| node.value().map(str::to_owned))
}

fn find_node_center(
    nodes: &[(egui::accesskit::NodeId, egui::accesskit::Node)],
    target: &str,
) -> Option<egui::Pos2> {
    nodes.iter().find_map(|(_, node)| {
        let label = accesskit_label(node)?;
        let stripped = label.strip_suffix(" ⏵").unwrap_or(&label);
        if stripped == target {
            let b = node.bounds()?;
            Some(egui::pos2(
                ((b.x0 + b.x1) * 0.5) as f32,
                ((b.y0 + b.y1) * 0.5) as f32,
            ))
        } else {
            None
        }
    })
}

fn run_viewport_frame(
    ctx: &egui::Context,
    world: &mut World,
    state: &mut ViewportPanelState,
    events: Vec<egui::Event>,
) -> Vec<(egui::accesskit::NodeId, egui::accesskit::Node)> {
    let time = ctx.input(|i| i.time) + 1.0 / 60.0;
    let mut output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 900.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        },
        |ui| {
            viewport_panel(ui, world, None, state);
        },
    );
    output.textures_delta.clear();
    output
        .platform_output
        .accesskit_update
        .map(|u| u.nodes)
        .unwrap_or_default()
}

fn click_at(
    ctx: &egui::Context,
    world: &mut World,
    state: &mut ViewportPanelState,
    pos: egui::Pos2,
) -> Vec<(egui::accesskit::NodeId, egui::accesskit::Node)> {
    run_viewport_frame(ctx, world, state, vec![egui::Event::PointerMoved(pos)]);
    run_viewport_frame(
        ctx,
        world,
        state,
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    run_viewport_frame(
        ctx,
        world,
        state,
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    run_viewport_frame(ctx, world, state, vec![])
}

/// VPD-02: the viewport toolbar edits only the focused (active) pane's quality preset and show
/// flags, leaving other panes untouched. Also verifies `editor.viewport_layout { active }` and
/// its `bad_pane` error code.
#[test]
fn vpd_02_toolbar_edits_focused_pane_only() {
    let root = regia_test_utils::unique_temp_dir("vpd-02-toolbar-focused");
    let mut world = editor_world(&root, "assets/maps/toolbar.level.ron");
    {
        let mut layout = world.resource_mut::<ViewportLayout>();
        layout.quad = true;
        layout.split = PaneSplit::SideBySide;
        layout.active = 1;
    }

    // `editor.viewport_layout { active }` switches the focused pane and rejects out-of-range panes.
    let switched = call(&mut world, "editor.viewport_layout", json!({ "active": 1 }));
    assert_eq!(switched["active"], json!(1));
    let (_, handler) = world
        .resource::<AgentExtension>()
        .method("editor.viewport_layout")
        .expect("viewport_layout");
    let err = handler(&mut world, &json!({ "active": 3 })).expect_err("pane 3 is hidden in side_by_side");
    assert_eq!(
        err.data.as_ref().and_then(|d| d.get("code")),
        Some(&json!("bad_pane"))
    );

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut state = ViewportPanelState::default();
    let nodes = run_viewport_frame(&ctx, &mut world, &mut state, vec![]);

    // Open the Quality combo on the focused pane (pane 1) and choose `game`.
    let quality_pos = find_node_center(&nodes, "Viewport quality").expect("Viewport quality combo");
    let nodes = click_at(&ctx, &mut world, &mut state, quality_pos);
    let game_pos = find_node_center(&nodes, "game").expect("game quality option");
    let nodes = click_at(&ctx, &mut world, &mut state, game_pos);

    // Open the Show menu on the focused pane (pane 1) and toggle `Grid` off.
    let show_pos = find_node_center(&nodes, "Show").expect("Show menu button");
    let nodes = click_at(&ctx, &mut world, &mut state, show_pos);
    let grid_pos = find_node_center(&nodes, "Grid").expect("Grid checkbox");
    let _ = click_at(&ctx, &mut world, &mut state, grid_pos);

    let layout = world.resource::<ViewportLayout>();
    assert_eq!(
        layout.pane_quality(1),
        ViewportQuality::Game,
        "focused pane 1 quality changed via toolbar"
    );
    assert!(
        !layout.display(1).show.grid,
        "focused pane 1 grid flag changed via toolbar"
    );
    assert_eq!(
        layout.pane_quality(0),
        ViewportQuality::Editor,
        "unfocused pane 0 quality stayed at default"
    );
    assert!(
        layout.display(0).show.grid,
        "unfocused pane 0 grid flag stayed at default"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Reopening a level in a world without a `ViewportLayout` resource must restore the saved
/// layout and panes instead of wiping the saved entry on disk.
#[test]
fn level_reopen_without_viewport_layout_preserves_saved_panes() {
    let root = regia_test_utils::unique_temp_dir("view-state-no-layout-res");
    let level_rel = "assets/maps/no_layout.level.ron";
    std::fs::create_dir_all(root.join("assets/maps")).expect("maps dir");

    {
        let mut world = editor_world(&root, level_rel);
        view_state::tick(&mut world);
        call(
            &mut world,
            "editor.viewport_layout",
            json!({ "preset": "quad", "kinds": [null, "bottom", "back", "opposite_side"], "active": 2 }),
        );
        call(
            &mut world,
            "editor.set_viewport",
            json!({ "pane": 1, "quality": "desktop_low", "colliders": true }),
        );
        view_state::flush(&mut world);
    }

    // Fresh world with no `ViewportLayout` resource (headless startup before any viewport call).
    {
        let mut world = World::new();
        regia_editor::agent_ext::install(&mut world);
        world.insert_resource(EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(OpenLevel {
            id: LevelId(Guid::new_random()),
            path: Some(root.join(level_rel)),
        });
        let mut undo = UndoStack::new();
        undo.mark_saved();
        world.insert_resource(undo);
        world.insert_resource(Selection::default());
        world.insert_resource(EditorCamera::default());

        view_state::tick(&mut world);
        let layout = world
            .get_resource::<ViewportLayout>()
            .expect("restore_panes must materialize ViewportLayout");
        assert_eq!(layout.layout_name(), "quad");
        assert_eq!(layout.active, 2);
        assert_eq!(layout.panes[1].kind, ViewKind::Bottom);
        assert_eq!(layout.pane_quality(1).name(), "desktop_low");
        assert!(layout.display(1).show.colliders);

        // The on-disk file must retain the saved layout and panes rather than wiping them.
        let disk = ViewStateDoc::from_text(
            &std::fs::read_to_string(view_state_path(&root)).expect("view state file"),
        )
        .expect("parse view state");
        let saved = &disk.levels[level_rel];
        assert_eq!(saved.layout.as_deref(), Some("quad"));
        assert_eq!(saved.active_pane, Some(2));
        assert_eq!(saved.panes.len(), 4);
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The separate play window resets editor-only display overrides (view mode, exposure, screen
/// percentage) while preserving pane 0's chosen quality preset.
#[test]
fn play_window_keeps_pane_0_quality_preset() {
    let _gpu = serial();
    let device = regia_render::RenderDevice::headless()
        .unwrap_or_else(|err| panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"));
    let mut world = World::new();
    world.insert_resource(EditorCamera::default());
    world.insert_resource(Selection::default());
    let mut layout = ViewportLayout::default();
    layout.panes[0].display.quality = ViewportQuality::Game;
    layout.panes[0].display.view_mode = ViewMode::Unlit;
    layout.panes[0].display.screen_percentage = 50;
    world.insert_resource(layout);

    let frame = regia_editor::render::render_play_window_gpu(&device, &mut world, [64, 48], false)
        .expect("play window frame");
    assert_eq!(
        frame.info.quality, "game",
        "play window must keep pane 0's chosen quality preset"
    );
    assert_eq!(
        frame.info.view_mode, "lit",
        "play window must still reset view_mode to lit"
    );
    assert_eq!(
        frame.info.screen_percentage, 100,
        "play window must still reset screen_percentage to 100"
    );
}

/// When `pane` is omitted, `editor.set_viewport` navigation fields (`fov`, `speed`, `near`, `far`)
/// target the perspective pane even when another pane is active; an explicit `pane` targets that
/// pane's camera.
#[test]
fn set_viewport_nav_defaults_to_perspective_pane_when_pane_omitted() {
    let root = regia_test_utils::unique_temp_dir("set-viewport-nav-target");
    let mut world = editor_world(&root, "assets/maps/nav.level.ron");
    call(
        &mut world,
        "editor.viewport_layout",
        json!({ "preset": "quad", "active": 2 }),
    );
    let ortho_fov_before = world.resource::<ViewportLayout>().panes[2].camera.fov_deg;

    let reply = call(
        &mut world,
        "editor.set_viewport",
        json!({ "fov": 90.0, "speed": 18.0 }),
    );
    assert_eq!(reply["fov"], json!(90.0), "reply fov: {reply}");
    assert_eq!(reply["speed"], json!(18.0), "reply speed: {reply}");
    assert_eq!(
        world.resource::<EditorCamera>().fov_deg,
        90.0,
        "omitting `pane` must update the perspective camera's fov"
    );
    assert_eq!(
        world.resource::<EditorCamera>().speed,
        18.0,
        "omitting `pane` must update the perspective camera's speed"
    );
    assert_eq!(
        world.resource::<ViewportLayout>().panes[2].camera.fov_deg,
        ortho_fov_before,
        "active orthographic pane must stay untouched when `pane` is omitted"
    );

    // Passing `pane: 2` explicitly edits pane 2's camera without disturbing pane 0.
    let explicit = call(
        &mut world,
        "editor.set_viewport",
        json!({ "pane": 2, "fov": 72.0 }),
    );
    assert_eq!(explicit["fov"], json!(72.0));
    assert_eq!(world.resource::<ViewportLayout>().panes[2].camera.fov_deg, 72.0);
    assert_eq!(world.resource::<EditorCamera>().fov_deg, 90.0);

    let _ = std::fs::remove_dir_all(&root);
}

/// `editor.set_viewport { grid, audio }` stays coherent with `ViewportSettings::{grid, audio}`:
/// readback reflects the effective master switch, enabling turns the master switch back on,
/// captures obey `ViewportSettings::grid`, and per-pane toggling in multi-pane mode keeps other
/// panes independent.
#[test]
fn set_viewport_grid_and_audio_sync_with_viewport_settings() {
    let _gpu = serial();
    let root = regia_test_utils::unique_temp_dir("set-viewport-grid-audio-sync");
    let mut world = editor_world(&root, "assets/maps/grid_sync.level.ron");
    world.insert_resource(ViewportSettings {
        grid: false,
        audio: false,
        ..ViewportSettings::default()
    });

    // Readback reflects the off master switches.
    let read = call(&mut world, "editor.set_viewport", json!({}));
    assert_eq!(
        read["grid"],
        json!(false),
        "grid readback must reflect ViewportSettings::grid = false"
    );
    assert_eq!(
        read["audio"],
        json!(false),
        "audio readback must reflect ViewportSettings::audio = false"
    );

    // Captures must also honor ViewportSettings::grid = false before re-enabling.
    let device = regia_render::RenderDevice::headless()
        .unwrap_or_else(|err| panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"));
    let req = regia_editor::render::PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: world.resource::<EditorCamera>().clone(),
        width: 128,
        height: 96,
        ids: true,
        warm_frames: 0,
        debug_view: regia_render::DebugViewMode::Lit,
        reference: None,
    };
    let capture_off = regia_editor::render::capture_pane(&device, &mut world, &req).expect("capture off");

    // Enabling grid and audio through set_viewport turns both the pane flags and master switches on.
    let enabled = call(
        &mut world,
        "editor.set_viewport",
        json!({ "grid": true, "audio": true }),
    );
    assert_eq!(enabled["grid"], json!(true));
    assert_eq!(enabled["audio"], json!(true));
    assert!(
        world.resource::<ViewportSettings>().grid,
        "set_viewport grid: true must re-enable ViewportSettings::grid"
    );
    assert!(
        world.resource::<ViewportSettings>().audio,
        "set_viewport audio: true must re-enable ViewportSettings::audio"
    );
    let capture_on = regia_editor::render::capture_pane(&device, &mut world, &req).expect("capture on");
    let diff_pixels = capture_off
        .image
        .pixels
        .iter()
        .zip(&capture_on.image.pixels)
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        diff_pixels > 0,
        "enabling grid via set_viewport must change captured pixels relative to ViewportSettings::grid = false"
    );

    // In multi-pane mode, turning grid off on pane 0 leaves pane 1's grid enabled.
    call(
        &mut world,
        "editor.viewport_layout",
        json!({ "preset": "side_by_side" }),
    );
    call(
        &mut world,
        "editor.set_viewport",
        json!({ "pane": 0, "grid": false }),
    );
    assert!(
        world.resource::<ViewportSettings>().grid,
        "disabling pane 0 grid while pane 1 wants grid must keep ViewportSettings::grid true"
    );
    assert_eq!(
        call(&mut world, "editor.set_viewport", json!({ "pane": 0 }))["grid"],
        json!(false)
    );
    assert_eq!(
        call(&mut world, "editor.set_viewport", json!({ "pane": 1 }))["grid"],
        json!(true)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Restoring saved panes enforces the invariant that pane 0 is perspective and panes 1-3 are
/// orthographic: mismatched hand-edited kinds are skipped.
#[test]
fn restore_panes_enforces_pane_0_perspective_invariant() {
    let root = regia_test_utils::unique_temp_dir("restore-pane-kind-invariant");
    let level_rel = "assets/maps/bad_kinds.level.ron";
    std::fs::create_dir_all(root.join("assets/maps")).expect("maps dir");
    std::fs::create_dir_all(root.join(".regia")).expect(".regia dir");
    let text = format!(
        r#"(
    format_version: 2,
    recent_levels: ["{level_rel}"],
    levels: {{
        "{level_rel}": (
            panes: {{
                0: (kind: "top", camera: (target: (0.0, 0.0, 0.0), distance: 15.0, yaw: 0.0, pitch: 0.0, speed: 6.0, fov_deg: 60.0)),
                1: (kind: "perspective", camera: (target: (1.0, 2.0, 3.0), distance: 12.0, yaw: 0.4, pitch: -0.2, speed: 6.0, fov_deg: 75.0)),
                2: (kind: "back", camera: (target: (0.0, 0.0, 0.0), distance: 25.0, yaw: 0.0, pitch: 0.0, speed: 6.0, fov_deg: 60.0)),
            }},
        ),
    }},
)"#
    );
    std::fs::write(view_state_path(&root), text).expect("write view state");

    let mut world = editor_world(&root, level_rel);
    view_state::tick(&mut world);

    let layout = world.resource::<ViewportLayout>();
    assert_eq!(
        layout.panes[0].kind,
        ViewKind::Perspective,
        "pane 0 must stay perspective even if a file lists an orthographic kind"
    );
    assert_eq!(
        layout.panes[1].kind,
        ViewKind::Top,
        "pane 1 must not accept perspective from a file"
    );
    assert_eq!(
        layout.panes[2].kind,
        ViewKind::Back,
        "valid orthographic kinds on panes 1-3 still restore"
    );
    assert_eq!(layout.panes[2].camera.distance, 25.0);

    let _ = std::fs::remove_dir_all(&root);
}

/// `editor.viewport_grid { origin }` edits the active pane by default (matching Show ▸ World
/// origin on the viewport toolbar) and edits the requested pane when `view` or `pane` is given.
#[test]
fn viewport_grid_origin_targets_active_pane_by_default() {
    let root = regia_test_utils::unique_temp_dir("viewport-grid-origin-pane");
    let mut world = editor_world(&root, "assets/maps/grid_origin.level.ron");
    call(
        &mut world,
        "editor.viewport_layout",
        json!({ "preset": "side_by_side", "active": 1 }),
    );

    let out = call(&mut world, "editor.viewport_grid", json!({ "origin": true }));
    assert_eq!(out["origin"], json!(true), "reply: {out}");
    let layout = world.resource::<ViewportLayout>();
    assert!(
        layout.display(1).show.origin,
        "active pane 1 origin must turn on when neither `view` nor `pane` is passed"
    );
    assert!(
        !layout.display(0).show.origin,
        "inactive pane 0 origin must stay off"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Covers `editor.capture_viewport { pane }` with differing per-pane show flags, per-pane
/// `editor.set_viewport { origin }`, and clamping an out-of-range `active_pane` on restore.
#[test]
fn capture_viewport_pane_and_active_pane_clamp_and_origin() {
    let root = regia_test_utils::unique_temp_dir("capture-pane-clamp-origin");
    let level_rel = "assets/maps/clamp.level.ron";
    std::fs::create_dir_all(root.join("assets/maps")).expect("maps dir");
    std::fs::create_dir_all(root.join(".regia")).expect(".regia dir");

    // 1) Restoring `side_by_side` (2 visible panes) with `active_pane: Some(3)` clamps to 0.
    let clamped_doc = format!(
        r#"(
    format_version: 2,
    recent_levels: ["{level_rel}"],
    levels: {{
        "{level_rel}": (
            layout: Some("side_by_side"),
            active_pane: Some(3),
            panes: {{}},
        ),
    }},
)"#
    );
    std::fs::write(view_state_path(&root), clamped_doc).expect("write clamped view state");
    let mut world = editor_world(&root, level_rel);
    world.insert_resource(ViewportSettings::default());
    view_state::tick(&mut world);
    {
        let layout = world.resource::<ViewportLayout>();
        assert_eq!(layout.layout_name(), "side_by_side");
        assert_eq!(
            layout.active, 0,
            "active_pane 3 must clamp to 0 when side_by_side shows only panes 0 and 1"
        );
    }

    // 2) `editor.set_viewport { pane, origin }` edits only the addressed pane's origin flag.
    let origin_reply = call(
        &mut world,
        "editor.set_viewport",
        json!({ "pane": 1, "origin": true }),
    );
    assert_eq!(origin_reply["origin"], json!(true));
    assert!(world.resource::<ViewportLayout>().display(1).show.origin);
    assert!(!world.resource::<ViewportLayout>().display(0).show.origin);

    // 3) `editor.capture_viewport { pane }` renders distinct images when two panes share the same
    // camera and view kind but have different show flags (grid off on pane 0 vs grid on on pane 1).
    let shared_cam = world.resource::<EditorCamera>().clone();
    world.resource_mut::<ViewportLayout>().panes[1].camera = shared_cam;
    call(
        &mut world,
        "editor.set_viewport",
        json!({ "pane": 0, "grid": false }),
    );
    call(
        &mut world,
        "editor.set_viewport",
        json!({ "pane": 1, "grid": true }),
    );
    let cap0 = call(
        &mut world,
        "editor.capture_viewport",
        json!({ "pane": 0, "view": "perspective", "width": 128, "height": 96 }),
    );
    let cap1 = call(
        &mut world,
        "editor.capture_viewport",
        json!({ "pane": 1, "view": "perspective", "width": 128, "height": 96 }),
    );
    let png0 = regia_editor::reference::base64_decode(cap0["png_base64"].as_str().expect("png0"))
        .expect("decode png0");
    let png1 = regia_editor::reference::base64_decode(cap1["png_base64"].as_str().expect("png1"))
        .expect("decode png1");
    assert_ne!(
        png0, png1,
        "two panes with different show flags must produce distinct captured frames"
    );

    let _ = std::fs::remove_dir_all(&root);
}
