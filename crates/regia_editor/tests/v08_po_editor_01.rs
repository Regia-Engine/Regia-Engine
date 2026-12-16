// SPDX-License-Identifier: MPL-2.0
//! Regression tests for editor viewport overlays, terrain rendering, animation
//! graph framing, UI designer layout and preview theme toggle, sequence preview
//! cleanup, level type registration, universal search, and match playlist
//! rotation editing (ADR-13681).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn shared_gpu_device() -> Option<&'static regia_render::RenderDevice> {
    static DEVICE: OnceLock<Option<regia_render::RenderDevice>> = OnceLock::new();
    DEVICE
        .get_or_init(|| regia_render::RenderDevice::headless().ok())
        .as_ref()
}

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::agent_ext::EditorProject;
use regia_editor::editor_prefs::{EditorConfigPaths, load_prefs};
use regia_editor::pie::{PlayKind, PlayOptions, start_play_with};
use regia_editor::shell::EditorShell;
use regia_editor::viewport::EditorCamera;
use regia_editor::views::ViewportLayout;
use serde_json::{Value, json};

fn base_app(config_dir: &Path, project_dir: Option<&Path>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    let world = app.world_mut();
    world.insert_resource(EditorConfigPaths::at(config_dir));
    world.insert_resource(regia_editor::viewport::GizmoState::default());
    world.insert_resource(regia_editor::command::UndoStack::new());
    world.insert_resource(regia_editor::selection::Selection::default());
    world.insert_resource(ViewportLayout::default());
    world.insert_resource(EditorCamera::default());
    regia_editor::mesh_source::register_level_types(world);
    if let Some(root) = project_dir {
        world.insert_resource(EditorProject {
            root: Some(root.to_path_buf()),
        });
    }
    load_prefs(world);
    regia_editor::agent_ext::install(world);
    app
}

fn base_world(config_dir: &Path, project_dir: Option<&Path>) -> World {
    let mut app = base_app(config_dir, project_dir);
    std::mem::take(app.world_mut())
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let ext = world.resource::<AgentExtension>().clone();
    let (_, handler) = ext
        .method(method)
        .ok_or_else(|| format!("method `{method}` is not registered"))?;
    handler(world, &params).map_err(|e| format!("{}: {}", e.code, e.message))
}

fn call_ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method} failed: {e}"))
}

fn node_label(node: &egui::accesskit::Node) -> Option<&str> {
    if node.role() == egui::accesskit::Role::Label {
        node.value().or_else(|| node.label())
    } else {
        node.label().or_else(|| node.value())
    }
}

/// Collects `(label, [min_x, min_y, max_x, max_y])` for every accesskit node with bounds,
/// and clears `textures_delta` so dropping `FullOutput` never panics on unwind.
fn accesskit_bounds(output: &mut egui::FullOutput) -> Vec<(String, [f64; 4])> {
    output.textures_delta.clear();
    let Some(update) = &output.platform_output.accesskit_update else {
        return Vec::new();
    };
    update
        .nodes
        .iter()
        .filter_map(|(_, node)| {
            let label = node_label(node)?.to_owned();
            let bounds = node.bounds()?;
            Some((label, [bounds.x0, bounds.y0, bounds.x1, bounds.y1]))
        })
        .collect()
}

/// PO-018: Viewport overlay groups respect collapsed state and `game_view` during Play/Simulate.
#[test]
fn po018_play_world_respects_collapsed_overlays_and_game_view() {
    let root = regia_test_utils::unique_temp_dir("po018-overlays-play");
    let config = root.join("config");
    let project = root.join("project");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::create_dir_all(&project).expect("project");
    let mut edit = base_world(&config, Some(&project));
    for group in ["view_show", "transform", "snap", "camera", "tools", "select"] {
        call_ok(
            &mut edit,
            "editor.viewport_overlays",
            json!({ "action": "set", "pane": "perspective", "group": group, "collapsed": true }),
        );
    }

    let mut session = start_play_with(
        &mut edit,
        None,
        PlayOptions {
            kind: PlayKind::Simulate,
            ..PlayOptions::default()
        },
    )
    .expect("start simulate");

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = EditorShell::new(None, Some(project));
    let mut run_frame = |edit: &mut World, play: &mut World| {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1920.0, 1080.0),
                )),
                ..Default::default()
            },
            |ui| {
                shell.ui(ui, edit, Some(play));
            },
        )
    };

    // Two frames so egui-area measured sizes settle.
    let mut first = run_frame(&mut edit, session.app.world_mut());
    first.textures_delta.clear();
    let mut output = run_frame(&mut edit, session.app.world_mut());
    let labels: Vec<String> = accesskit_bounds(&mut output)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert!(
        labels.iter().any(|l| l.contains("View / Show overlay")),
        "precondition: play viewport draws the overlay groups when game_view is false; saw {labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l.contains("Game view (G)")),
        "collapsed View/Show overlay must stay collapsed during Simulate; found expanded control in {labels:?}"
    );

    // Expanding `view_show` via agent during play takes effect, then `game_view: true` hides all
    // six overlay groups.
    call_ok(
        &mut edit,
        "editor.viewport_overlays",
        json!({ "action": "set", "pane": "perspective", "group": "view_show", "collapsed": false }),
    );
    let mut settle = run_frame(&mut edit, session.app.world_mut());
    settle.textures_delta.clear();
    let mut expanded = run_frame(&mut edit, session.app.world_mut());
    let expanded_labels: Vec<String> = accesskit_bounds(&mut expanded)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert!(
        expanded_labels.iter().any(|l| l.contains("Game view (G)")),
        "expanding view_show during Simulate should sync to the play viewport"
    );

    call_ok(&mut edit, "editor.set_viewport", json!({ "game_view": true }));
    let mut settle2 = run_frame(&mut edit, session.app.world_mut());
    settle2.textures_delta.clear();
    let mut game_view_out = run_frame(&mut edit, session.app.world_mut());
    let gv_labels: Vec<String> = accesskit_bounds(&mut game_view_out)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert!(
        !gv_labels.iter().any(|l| l.contains("View / Show overlay")),
        "game_view: true must hide the six viewport overlay groups during Simulate; saw {gv_labels:?}"
    );
    assert!(
        !gv_labels.iter().any(|l| l.contains("Game view (G)")),
        "game_view: true must not draw expanded overlay controls during Simulate"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// PO-019: Terrain created with `editor.terrain_create` + `editor.new_level { template: "open_world" }`
/// spawns and draws non-sky terrain pixels in `capture_viewport`.
#[test]
fn po019_terrain_create_plus_open_world_draws_in_viewport() {
    let Some(device) = shared_gpu_device() else {
        eprintln!("skipped: no headless GPU device");
        return;
    };
    let root = regia_test_utils::unique_temp_dir("po019-terrain-open-world");
    let config = root.join("config");
    let project = root.join("project");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::create_dir_all(project.join("assets/maps")).expect("assets/maps");
    std::fs::create_dir_all(project.join("assets/levels")).expect("assets/levels");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let src_hf = workspace.join("samples/showcase/example_scene/heightfield.png");
    std::fs::copy(&src_hf, project.join("assets/valley_source.png")).expect("copy heightfield");

    let mut world = base_world(&config, Some(&project));
    let created = call_ok(
        &mut world,
        "editor.terrain_create",
        json!({
            "name": "valley",
            "folder": "assets/maps",
            "heightmap": "assets/valley_source.png",
            "size": 257,
            "cell_size": 2.0,
            "layers": ["grass", "rock", "dirt"],
            "wait": true,
        }),
    );
    assert_eq!(created["state"], "done", "terrain_create finished: {created}");

    let level = call_ok(
        &mut world,
        "editor.new_level",
        json!({ "template": "open_world", "discard": true }),
    );
    assert_eq!(
        level["terrain"], "maps/valley/valley.terrain.layers.ron",
        "open_world picks up the project terrain: {level}"
    );
    call_ok(
        &mut world,
        "editor.save_level",
        json!({ "path": "assets/levels/valley.level.ron" }),
    );
    regia_editor::terrain_tool::frame_effects(&mut world);

    let terrains: Vec<_> = world
        .query::<(Entity, &regia_terrain::Terrain)>()
        .iter(&world)
        .map(|(e, t)| {
            (
                e,
                t.map.world_width(),
                t.map.height_scale(),
                t.map.height_offset(),
                t.map.sample_bilinear(0.0, 0.0),
            )
        })
        .collect();
    assert_eq!(
        terrains.len(),
        1,
        "open_world level should have spawned one Terrain entity: {terrains:?}"
    );
    let (_, width, scale, offset, center_h) = terrains[0];
    eprintln!(
        "PO-019 terrain: width={width}, height_scale={scale}, height_offset={offset}, center_h={center_h}"
    );

    // Camera above the center of the terrain looking straight down at it, with grid/proxies off.
    let mut layout = ViewportLayout::default();
    let show = &mut layout.display_mut(0).show;
    show.grid = false;
    show.proxies = false;
    show.icons = false;
    layout.game_view = true;
    world.insert_resource(layout);
    let camera = EditorCamera {
        target: regia_core::math::Vec3::new(0.0, center_h, 0.0),
        distance: 80.0,
        yaw: 0.4,
        pitch: 0.7,
        ..Default::default()
    };

    let with_terrain = regia_editor::render::capture_viewport(device, &mut world, &camera, [256.0, 256.0])
        .expect("capture with terrain");

    // Capture the exact same camera without the terrain entity (pure sky backdrop).
    let terrain_entity = terrains[0].0;
    world.despawn(terrain_entity);
    let without_terrain = regia_editor::render::capture_viewport(device, &mut world, &camera, [256.0, 256.0])
        .expect("capture without terrain");

    let changed_pixels = with_terrain
        .pixels
        .iter()
        .zip(without_terrain.pixels.iter())
        .filter(|(a, b)| a != b)
        .count();
    let total = with_terrain.pixels.len();
    eprintln!("PO-019 changed_pixels={changed_pixels} / {total}");
    assert!(
        changed_pixels > total / 10,
        "terrain must visibly draw in capture_viewport (only {changed_pixels}/{total} pixels differed from empty sky)"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// PO-021(a): Anim Graph panel provides a "Frame all" control that reframes the canvas.
#[test]
fn po021a_anim_graph_canvas_has_frame_all() {
    let root = regia_test_utils::unique_temp_dir("po021a-anim-frame-all");
    std::fs::create_dir_all(&root).expect("temp dir");
    let mut world = base_world(&root, None);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let mut output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            ..Default::default()
        },
        |ui| {
            regia_editor::anim::graph_panel::anim_graph_panel(ui, &mut world, None);
        },
    );
    let labels: Vec<String> = accesskit_bounds(&mut output)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert!(
        labels.iter().any(|l| l == "Frame all"),
        "Anim Graph panel must expose a 'Frame all' button; saw labels: {labels:?}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// PO-021(b): At ~1250 px panel width, UI Designer preview controls (including "Device") do not
/// overflow into the Inspector column or overlap the "classes" field.
#[test]
fn po021b_ui_designer_columns_do_not_overlap_at_1250px() {
    let root = regia_test_utils::unique_temp_dir("po021b-ui-designer-width");
    std::fs::create_dir_all(&root).expect("temp dir");
    let mut world = base_world(&root, None);
    call_ok(&mut world, "editor.ui_designer_open", json!({ "new": true }));
    call_ok(
        &mut world,
        "editor.ui_designer_edit",
        json!({ "op": "add", "parent": "/", "preset": "button" }),
    );
    call_ok(
        &mut world,
        "editor.ui_designer_edit",
        json!({ "op": "select", "node": "/0" }),
    );

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1250.0, 800.0),
            )),
            ..Default::default()
        },
        |ui| {
            regia_editor::ui_designer_panel::ui_designer_panel(ui, &mut world);
        },
    );
    let bounds = accesskit_bounds(&mut output);
    let find = |needle: &str| {
        bounds
            .iter()
            .find(|(l, _)| l == needle)
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("expected node `{needle}` in UI Designer; got {bounds:?}"))
    };
    let device_rect = find("Device");
    let inspector_rect = find("Inspector");
    let classes_rect = find("classes");

    assert!(
        device_rect[2] <= inspector_rect[0] + 1.0,
        "Device checkbox ({device_rect:?}) overflows into Inspector column (x0={})",
        inspector_rect[0]
    );
    let overlaps_classes = device_rect[0] < classes_rect[2]
        && device_rect[2] > classes_rect[0]
        && device_rect[1] < classes_rect[3]
        && device_rect[3] > classes_rect[1];
    assert!(
        !overlaps_classes,
        "Device checkbox ({device_rect:?}) overlaps classes field ({classes_rect:?})"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// PO-021(c): A sequence preview player spawned by `editor.seq_curve_open` does not survive
/// `editor.new_level` or `editor.open_level`.
#[test]
fn po021c_seq_curve_open_player_cleared_on_level_switch() {
    let root = regia_test_utils::unique_temp_dir("po021c-seq-level-switch");
    let config = root.join("config");
    let project = root.join("project");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::create_dir_all(project.join("assets/cine")).expect("cine");
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels");

    let seq_ron = r#"(version: 1, name: "intro", tracks: [(name: "fade", target: "ui", property: "opacity", keys: Float([(time: 0.0, value: 0.0), (time: 2.0, value: 1.0)]))])"#;
    std::fs::write(project.join("assets/cine/intro.seq.ron"), seq_ron).expect("write seq");

    let mut world = base_world(&config, Some(&project));
    call_ok(
        &mut world,
        "editor.new_level",
        json!({ "template": "empty", "discard": true }),
    );
    call_ok(
        &mut world,
        "editor.save_level",
        json!({ "path": "assets/levels/a.level.ron" }),
    );

    // Open sequence -> spawns editor-only preview player.
    call_ok(
        &mut world,
        "editor.seq_curve_open",
        json!({ "path": "assets/cine/intro.seq.ron" }),
    );
    assert_eq!(
        world
            .query::<&regia_framework::sequencer::SequencePlayer>()
            .iter(&world)
            .count(),
        1,
        "precondition: seq_curve_open spawns a SequencePlayer"
    );

    // new_level clears the editor-only sequence preview player.
    call_ok(
        &mut world,
        "editor.new_level",
        json!({ "template": "empty", "discard": true }),
    );
    assert_eq!(
        world
            .query::<&regia_framework::sequencer::SequencePlayer>()
            .iter(&world)
            .count(),
        0,
        "editor.new_level must clear the sequence preview player from editor.seq_curve_open"
    );

    // Open sequence again, then open_level must also clear it.
    call_ok(
        &mut world,
        "editor.seq_curve_open",
        json!({ "path": "assets/cine/intro.seq.ron" }),
    );
    assert_eq!(
        world
            .query::<&regia_framework::sequencer::SequencePlayer>()
            .iter(&world)
            .count(),
        1
    );
    regia_editor::level_io::open_level_file(&mut world, &project.join("assets/levels/a.level.ron"))
        .expect("open level");
    regia_editor::level_io::reset_edit_state(&mut world);
    assert_eq!(
        world
            .query::<&regia_framework::sequencer::SequencePlayer>()
            .iter(&world)
            .count(),
        0,
        "editor.open_level must clear the sequence preview player from editor.seq_curve_open"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// PO-021(d): A saved `basic_lit` level reopens with a real `PlayerStart` component without a game
/// crate (never skipped as unregistered and never drawn as an empty proxy box).
#[test]
fn po021d_basic_lit_player_start_registered_without_game_crate() {
    let root = regia_test_utils::unique_temp_dir("po021d-player-start");
    let config = root.join("config");
    let project = root.join("project");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels");

    let mut author = base_world(&config, Some(&project));
    call_ok(
        &mut author,
        "editor.new_level",
        json!({ "template": "basic_lit", "discard": true }),
    );
    call_ok(
        &mut author,
        "editor.save_level",
        json!({ "path": "assets/levels/basic.level.ron" }),
    );

    // Fresh editor world without a game crate (only `register_level_types`): open the saved level.
    let mut reopened = base_world(&config, Some(&project));
    regia_editor::level_io::open_level_file(&mut reopened, &project.join("assets/levels/basic.level.ron"))
        .expect("open basic_lit");
    let starts: Vec<Entity> = reopened
        .query_filtered::<Entity, With<regia_framework::player::PlayerStart>>()
        .iter(&reopened)
        .collect();
    assert_eq!(
        starts.len(),
        1,
        "reopened basic_lit must spawn PlayerStart with regia_framework::player::PlayerStart registered"
    );
    // And PlayerStart must not draw as an empty proxy box (only Floor is a mesh, Sun is a light).
    if let Some(device) = shared_gpu_device() {
        let camera = EditorCamera::default();
        let req = regia_editor::render::PaneRequest {
            pane: 0,
            kind: regia_editor::views::ViewKind::Perspective,
            camera,
            width: 128,
            height: 128,
            ids: false,
            warm_frames: 0,
            debug_view: regia_render::DebugViewMode::Lit,
            reference: None,
        };
        let frame = regia_editor::render::capture_pane(device, &mut reopened, &req).expect("capture");
        assert_eq!(
            frame.info.proxies, 0,
            "PlayerStart must use its flag/arrow helper, never a white proxy cube"
        );
    }
    let _ = std::fs::remove_dir_all(root);
}

/// PO-022(b): `editor.ui_designer_preview` controls and reports the panel's Themed toggle.
#[test]
fn po022b_ui_designer_preview_controls_themed_toggle() {
    let root = regia_test_utils::unique_temp_dir("po022b-ui-designer-themed");
    std::fs::create_dir_all(&root).expect("temp dir");
    let mut world = base_world(&root, None);
    call_ok(&mut world, "editor.ui_designer_open", json!({ "new": true }));

    let on = call_ok(
        &mut world,
        "editor.ui_designer_preview",
        json!({ "themed": true }),
    );
    assert_eq!(on["themed"], true, "themed=true must be returned: {on}");
    let kept = call_ok(&mut world, "editor.ui_designer_preview", json!({}));
    assert_eq!(
        kept["themed"], true,
        "themed state must persist across preview calls"
    );
    let off = call_ok(
        &mut world,
        "editor.ui_designer_preview",
        json!({ "themed": false }),
    );
    assert_eq!(off["themed"], false, "themed=false must turn themed off: {off}");

    let _ = std::fs::remove_dir_all(root);
}

/// PO-022(c): `editor.search` populates the open Search everything popup when it is open.
#[test]
fn po022c_editor_search_types_into_open_popup() {
    let root = regia_test_utils::unique_temp_dir("po022c-editor-search-popup");
    std::fs::create_dir_all(&root).expect("temp dir");
    let mut world = base_world(&root, None);
    regia_editor::command_palette::run(&mut world, "search.everything").expect("open popup");
    assert!(
        world
            .resource::<regia_editor::universal_search::UniversalSearch>()
            .open,
        "precondition: search popup is open"
    );

    call_ok(&mut world, "editor.search", json!({ "query": "grid" }));
    let search = world.resource::<regia_editor::universal_search::UniversalSearch>();
    assert_eq!(
        search.query, "grid",
        "editor.search must populate the open popup's query box"
    );
    assert!(
        search.run.is_some(),
        "editor.search must populate the open popup's search run"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// PO-023: `editor.playlist_edit` edits and persists rotation fields: `weight`, `min_players`,
/// `max_players`, `order` and `no_repeat_last`.
#[test]
fn po023_playlist_edit_supports_rotation_fields() {
    let root = regia_test_utils::unique_temp_dir("po023-playlist-rotation");
    let config = root.join("config");
    let project = root.join("project");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::create_dir_all(project.join("assets/rules")).expect("rules");
    let mut world = base_world(&config, Some(&project));

    call_ok(
        &mut world,
        "editor.playlist_edit",
        json!({ "op": "open", "path": "assets/rotation.playlist.ron", "create": true }),
    );
    let added = call_ok(
        &mut world,
        "editor.playlist_edit",
        json!({
            "op": "add",
            "row": {
                "map_id": "levels/a.level.ron",
                "mode": "tdm",
                "options": {},
                "weight": 3,
                "min_players": 2,
                "max_players": 8,
            }
        }),
    );
    assert_eq!(added["playlist"]["rows"][0]["weight"], 3);
    assert_eq!(added["playlist"]["rows"][0]["min_players"], 2);
    assert_eq!(added["playlist"]["rows"][0]["max_players"], 8);

    let edited = call_ok(
        &mut world,
        "editor.playlist_edit",
        json!({
            "op": "set_row",
            "index": 0,
            "row": { "weight": 5, "min_players": null, "max_players": 12 }
        }),
    );
    assert_eq!(edited["playlist"]["rows"][0]["weight"], 5);
    assert!(edited["playlist"]["rows"][0]["min_players"].is_null());
    assert_eq!(edited["playlist"]["rows"][0]["max_players"], 12);

    let ordered = call_ok(
        &mut world,
        "editor.playlist_edit",
        json!({ "op": "set_order", "order": { "weighted": { "seed": 42 } } }),
    );
    assert_eq!(
        ordered["playlist"]["order"],
        json!({ "weighted": { "seed": 42 } })
    );

    let repeat = call_ok(
        &mut world,
        "editor.playlist_edit",
        json!({ "op": "set_no_repeat_last", "no_repeat_last": 2 }),
    );
    assert_eq!(repeat["playlist"]["no_repeat_last"], 2);

    call_ok(&mut world, "editor.playlist_edit", json!({ "op": "save" }));
    let saved_text =
        std::fs::read_to_string(project.join("assets/rotation.playlist.ron")).expect("read saved");
    let parsed = regia_net::formats::PlaylistFile::from_ron(&saved_text).expect("parse saved");
    assert_eq!(
        parsed.order,
        regia_framework::rules::playlist::PlaylistOrder::Weighted { seed: 42 }
    );
    assert_eq!(parsed.no_repeat_last, 2);
    assert_eq!(parsed.entries[0].weight, 5);
    assert_eq!(parsed.entries[0].min_players, None);
    assert_eq!(parsed.entries[0].max_players, Some(12));

    // Undo restores previous no_repeat_last and order cleanly.
    call_ok(&mut world, "editor.undo", json!({}));
    let after_undo_repeat = call_ok(&mut world, "editor.match_rules_state", json!({}));
    assert_eq!(after_undo_repeat["playlist"]["no_repeat_last"], 0);
    call_ok(&mut world, "editor.undo", json!({}));
    let after_undo_order = call_ok(&mut world, "editor.match_rules_state", json!({}));
    assert_eq!(after_undo_order["playlist"]["order"], "in_order");

    let _ = std::fs::remove_dir_all(root);
}
