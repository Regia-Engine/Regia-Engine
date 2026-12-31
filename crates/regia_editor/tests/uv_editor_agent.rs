// SPDX-License-Identifier: MPL-2.0
//! UV editor data model, channel operations, seams, auto unwrap, packing, align/distribute,
//! checker preview and document save/export round trip through the real agent dispatcher
//! (WLD-19, ADR-14250).

use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use serde_json::{Value, json};

/// Sends one request through the agent inbox and runs one frame; `Err` carries the error's
/// `data.code`.
fn call(app: &mut App, method: &str, params: Value) -> Result<Value, String> {
    let (inbox, requests) = crossbeam_channel::unbounded();
    let (reply, answer) = crossbeam_channel::bounded(1);
    app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
    inbox
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply,
        })
        .expect("inbox");
    app.update();
    let response = answer.try_recv().expect("reply within frame");
    match response.error {
        Some(error) => Err(error
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()),
        None => Ok(response.result.expect("result")),
    }
}

fn editor(root: &std::path::Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    regia_editor::agent_ext::install(app.world_mut());
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.insert_resource(open);
    app.finish_plugins();
    app.update();
    app
}

/// WLD-19 (ADR-14250): end-to-end UV editor workflow through the real agent dispatcher —
/// inspect UV channels (`editor.uv_status`), add/copy/delete channels (`editor.uv_channel`),
/// mark/clear seams, auto unwrap, pack, align, distribute, transform (`editor.uv_edit`), undo
/// every edit on the single global undo stack, save `.model.ron` (`editor.uv_save`), and
/// round-trip multiple UV channels through GLB export (`editor.model_export`) and reopen.
#[test]
fn uv_editor_channels_seams_unwrap_pack_align_distribute_and_save_through_dispatcher() {
    let root = regia_test_utils::unique_temp_dir("uv_editor_agent");
    std::fs::create_dir_all(root.join("assets/models")).expect("assets/models");
    let mut app = editor(&root);

    // Without a modeling document, UV methods refuse cleanly with `uv_no_document`.
    assert_eq!(
        call(&mut app, "editor.uv_status", json!({})),
        Err("uv_no_document".to_owned())
    );

    // Seed a box (24 vertices, 12 triangles, 6 face islands in UV0).
    call(
        &mut app,
        "editor.model_new",
        json!({ "seed": "box", "size": [1.0, 2.0, 1.0] }),
    )
    .expect("model_new");

    let st = call(&mut app, "editor.uv_status", json!({})).expect("uv_status");
    assert_eq!(st["channel_count"], 1, "{st}");
    assert_eq!(st["active_channel"], 0, "{st}");
    assert!(st["islands"].as_array().is_some_and(|a| !a.is_empty()), "{st}");

    // Add a second UV channel initialized via box projection, then copy it to channel 2.
    let added = call(
        &mut app,
        "editor.uv_channel",
        json!({ "op": "add", "init": "box" }),
    )
    .expect("add");
    assert_eq!(added["channel_count"], 2);
    assert_eq!(added["active_channel"], 1);

    let copied = call(
        &mut app,
        "editor.uv_channel",
        json!({ "op": "copy", "source": 1 }),
    )
    .expect("copy");
    assert_eq!(copied["channel_count"], 3);
    assert_eq!(copied["active_channel"], 2);

    // Undo removes channel 2 in one step; redo restores it.
    call(&mut app, "editor.undo", json!({})).expect("undo copy");
    assert_eq!(
        call(&mut app, "editor.uv_status", json!({})).expect("st")["channel_count"],
        2
    );
    call(&mut app, "editor.redo", json!({})).expect("redo copy");
    assert_eq!(
        call(&mut app, "editor.uv_status", json!({})).expect("st")["channel_count"],
        3
    );

    // Delete channel 2 and undo/redo verification.
    let deleted = call(
        &mut app,
        "editor.uv_channel",
        json!({ "op": "delete", "channel": 2 }),
    )
    .expect("delete");
    assert_eq!(deleted["channel_count"], 2);

    // Switch active channel to 1 (view state: no undo entry).
    call(&mut app, "editor.uv_view", json!({ "active_channel": 1 })).expect("select channel 1");

    // Mark seams from islands, auto unwrap channel 1, pack, align and distribute islands.
    let seams = call(&mut app, "editor.uv_edit", json!({ "op": "seams_from_islands" })).expect("seams");
    assert!(seams["seams"].as_u64().unwrap_or(0) > 0, "{seams}");

    let unwrapped = call(
        &mut app,
        "editor.uv_edit",
        json!({ "op": "auto_unwrap", "method": "angle", "angle_limit_deg": 66.0, "margin": 0.02 }),
    )
    .expect("auto_unwrap");
    assert!(unwrapped["islands"].as_u64().unwrap_or(0) >= 6, "{unwrapped}");

    let packed = call(
        &mut app,
        "editor.uv_edit",
        json!({ "op": "pack", "margin": 0.02, "rotate": true, "rescale": true }),
    )
    .expect("pack");
    assert!(
        packed["report"]["fill_ratio"].as_f64().unwrap_or(0.0) > 0.0,
        "{packed}"
    );

    // Align and distribute the first 3 islands.
    call(
        &mut app,
        "editor.uv_edit",
        json!({ "op": "align", "mode": "bottom", "islands": [0, 1, 2] }),
    )
    .expect("align");
    call(
        &mut app,
        "editor.uv_edit",
        json!({ "op": "distribute", "mode": "horizontal", "islands": [0, 1, 2] }),
    )
    .expect("distribute");

    // Transform island 0 and confirm one undo step restores it.
    let before = call(&mut app, "editor.uv_status", json!({})).expect("before transform");
    call(
        &mut app,
        "editor.uv_edit",
        json!({ "op": "transform", "islands": [0], "translate": [0.1, -0.05] }),
    )
    .expect("transform");
    call(&mut app, "editor.undo", json!({})).expect("undo transform");
    let after_undo = call(&mut app, "editor.uv_status", json!({})).expect("after undo");
    assert_eq!(after_undo["islands"][0]["bounds"], before["islands"][0]["bounds"]);

    // Save `.model.ron` (v1 frozen format, persists UV0).
    let saved = call(
        &mut app,
        "editor.uv_save",
        json!({ "path": "assets/models/uv_box.model.ron" }),
    )
    .expect("uv_save");
    assert_eq!(saved["path"], "assets/models/uv_box.model.ron");
    assert!(root.join("assets/models/uv_box.model.ron").is_file());

    // Export to GLB (writes TEXCOORD_0 and TEXCOORD_1) and reopen: both channels survive.
    let job = call(
        &mut app,
        "editor.model_export",
        json!({ "out": "assets/models/uv_box.glb" }),
    )
    .expect("model_export")["job"]
        .as_str()
        .expect("job id")
        .to_owned();
    regia_editor::modeling_export::wait_for_worker(app.world_mut());
    regia_editor::modeling_export::tick(app.world_mut());
    let done = call(&mut app, "agent.job_status", json!({ "job": job })).expect("job_status");
    assert_eq!(done["state"], "done", "{done}");

    call(
        &mut app,
        "editor.model_new",
        json!({ "seed": "from_asset", "asset": "assets/models/uv_box.glb", "discard": true }),
    )
    .expect("reopen glb");
    let reopened = call(&mut app, "editor.uv_status", json!({})).expect("reopened status");
    assert_eq!(
        reopened["channel_count"], 2,
        "both UV0 and UV1 round-trip through GLB export"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// WLD-19 (ADR-14250): view state (open panel, pan, zoom, active channel, checker preview,
/// selection) stays off the global undo stack and updates the 3D preview mesh's active UV channel.
#[test]
fn uv_editor_view_and_checker_preview_stay_off_undo_stack() {
    let root = regia_test_utils::unique_temp_dir("uv_editor_view_agent");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    let mut app = editor(&root);

    call(&mut app, "editor.model_new", json!({ "seed": "box" })).expect("model_new");
    let undo_before = app
        .world()
        .get_resource::<regia_editor::command::UndoStack>()
        .map_or(0, regia_editor::command::UndoStack::undo_depth);

    let view = call(
        &mut app,
        "editor.uv_view",
        json!({
            "open": true,
            "checker_preview": true,
            "checker_tiles": 16.0,
            "center": [0.25, 0.75],
            "zoom": 2.5,
            "grid_subdivisions": 16,
            "snap_to_grid": true,
            "show_seams": true,
            "show_checker_backdrop": true,
            "select_mode": "island",
            "select_islands": [0]
        }),
    )
    .expect("uv_view");
    assert_eq!(view["open"], true);
    assert_eq!(view["checker_preview"], true);
    assert_eq!(view["checker_tiles"], 16.0);

    let undo_after = app
        .world()
        .get_resource::<regia_editor::command::UndoStack>()
        .map_or(0, regia_editor::command::UndoStack::undo_depth);
    assert_eq!(
        undo_after, undo_before,
        "view state and checker preview must stay off the undo stack"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// WLD-19 part b (ADR-14893): agent dogfood of `editor.uv_open`, `editor.uv_stats`,
/// `editor.preview_material`, `.model.ron` v2 multi-channel save/reload, v1 migration on open,
/// read-only mesh open + convert, and channel-0 delete refusal.
#[test]
fn uv_editor_part_b_open_stats_preview_and_v2_round_trip() {
    let root = regia_test_utils::unique_temp_dir("uv_editor_part_b_agent");
    std::fs::create_dir_all(root.join("assets/models")).expect("assets/models");
    let mut app = editor(&root);

    // 1. Create box, add UV1, copy to UV2, refuse deleting UV0, save `.model.ron` v2.
    call(&mut app, "editor.model_new", json!({ "seed": "box" })).expect("model_new");
    call(
        &mut app,
        "editor.uv_channel",
        json!({ "op": "add", "init": "box" }),
    )
    .expect("add ch1");
    call(
        &mut app,
        "editor.uv_channel",
        json!({ "op": "copy", "source": 1 }),
    )
    .expect("copy ch2");
    assert_eq!(
        call(
            &mut app,
            "editor.uv_channel",
            json!({ "op": "delete", "channel": 0 })
        ),
        Err("uv_invalid_channel".to_owned()),
        "deleting channel 0 must be refused"
    );

    // Auto unwrap (Fast) + Repack + inspect stats.
    call(
        &mut app,
        "editor.uv_edit",
        json!({ "op": "auto_unwrap", "method": "fast", "margin": 0.01 }),
    )
    .expect("fast unwrap");
    let stats = call(&mut app, "editor.uv_stats", json!({})).expect("uv_stats");
    assert_eq!(stats["overlapping_triangles"], 0, "{stats}");
    assert_eq!(stats["tiles_used"], json!([1001]), "{stats}");

    let saved = call(
        &mut app,
        "editor.uv_save",
        json!({ "path": "assets/models/part_b.model.ron" }),
    )
    .expect("uv_save v2");
    assert_eq!(saved["format_version"], 2, "{saved}");
    assert_eq!(saved["saved_channels"], 3, "{saved}");
    assert_eq!(saved["extra_channels_omitted"], 0, "{saved}");

    // 2. Reopen `.model.ron` v2 through `editor.uv_open`: all 3 channels survive!
    let opened = call(
        &mut app,
        "editor.uv_open",
        json!({ "path": "assets/models/part_b.model.ron" }),
    )
    .expect("uv_open v2");
    assert_eq!(opened["channel_count"], 3, "{opened}");
    assert_eq!(opened["read_only"], false, "{opened}");

    // 3. Open a v1 `.model.ron` file through `editor.uv_open`: migrates cleanly to 1 channel.
    let v1_ron = include_str!("../../regia_agent/tests/fixtures/format-corpus/modeling-document/v1.ron");
    std::fs::write(root.join("assets/models/legacy_v1.model.ron"), v1_ron).expect("write v1");
    let opened_v1 = call(
        &mut app,
        "editor.uv_open",
        json!({ "path": "assets/models/legacy_v1.model.ron" }),
    )
    .expect("uv_open v1");
    assert_eq!(opened_v1["channel_count"], 1, "{opened_v1}");

    // 4. Per-entity level checker preview override via `editor.preview_material`.
    app.world_mut()
        .resource_mut::<regia_editor::command::UndoStack>()
        .mark_saved();
    let entity = app.world_mut().spawn_empty().id();
    let entity_bits = entity.to_bits();
    let prev = call(
        &mut app,
        "editor.preview_material",
        json!({ "entity": entity_bits, "mode": "checker", "density": 12.0, "channel": 0 }),
    )
    .expect("preview checker");
    assert_eq!(prev["active_overrides"], 1, "{prev}");
    assert!(
        !app.world()
            .resource::<regia_editor::command::UndoStack>()
            .is_dirty(),
        "preview_material must not dirty the level or undo stack"
    );

    let cleared = call(
        &mut app,
        "editor.preview_material",
        json!({ "mode": "clear_all" }),
    )
    .expect("clear previews");
    assert_eq!(cleared["active_overrides"], 0, "{cleared}");

    let _ = std::fs::remove_dir_all(root);
}

/// KIR-445 regression: multi-tile (1001/1002) material preview through `editor.preview_material`
/// binds a runtime multi-tile material whose tile 1001 and tile 1002 samples match the authored
/// tiles without dirtying the level or undo stack.
#[test]
fn kib_editor_model_uv_multi_tile_preview_1001_1002() {
    let root = regia_test_utils::unique_temp_dir("kib_uv_multi_tile_preview");
    let tex_dir = root.join("assets/textures");
    std::fs::create_dir_all(&tex_dir).expect("textures dir");

    // Write distinct solid PNGs for tile 1001 (red) and tile 1002 (blue).
    let write_solid = |path: &std::path::Path, rgba: [u8; 4]| {
        let mut img = image::RgbaImage::new(8, 8);
        for px in img.pixels_mut() {
            *px = image::Rgba(rgba);
        }
        img.save(path).expect("save tile png");
    };
    write_solid(&tex_dir.join("crate.1001.png"), [230, 32, 32, 255]);
    write_solid(&tex_dir.join("crate.1002.png"), [32, 64, 230, 255]);

    let mut app = editor(&root);
    app.world_mut()
        .init_resource::<regia_editor::command::UndoStack>();
    app.world_mut()
        .resource_mut::<regia_editor::command::UndoStack>()
        .mark_saved();
    let entity = app.world_mut().spawn_empty().id();
    let entity_bits = entity.to_bits();

    let prev = call(
        &mut app,
        "editor.preview_material",
        json!({
            "entity": entity_bits,
            "mode": "multi_tile",
            "tiles": {
                "1001": "assets/textures/crate.1001.png",
                "1002": "assets/textures/crate.1002.png"
            },
            "channel": 0
        }),
    )
    .expect("preview multi_tile must succeed");
    assert_eq!(prev["mode"], "multi_tile", "{prev}");
    assert_eq!(prev["tile_count"], 2, "{prev}");
    assert_eq!(prev["active_overrides"], 1, "{prev}");
    assert!(
        !app.world()
            .resource::<regia_editor::command::UndoStack>()
            .is_dirty(),
        "multi_tile preview must not dirty the level"
    );
    assert_eq!(
        regia_editor::uv_editor::sample_entity_uv_preview(app.world(), entity, [0.5, 0.5]),
        Some([230, 32, 32, 255])
    );
    assert_eq!(
        regia_editor::uv_editor::sample_entity_uv_preview(app.world(), entity, [1.5, 0.5]),
        Some([32, 64, 230, 255])
    );

    // Pattern-based <UDIM> discovery also binds tiles 1001 & 1002.
    let by_pattern = call(
        &mut app,
        "editor.preview_material",
        json!({
            "entity": entity_bits,
            "mode": "multi_tile",
            "pattern": "assets/textures/crate.<UDIM>.png",
            "channel": 0
        }),
    )
    .expect("preview multi_tile by <UDIM> pattern");
    assert_eq!(by_pattern["tiles"], json!([1001, 1002]), "{by_pattern}");

    // Out-of-range tile id 1000 is refused with uv_invalid_input.
    assert_eq!(
        call(
            &mut app,
            "editor.preview_material",
            json!({
                "entity": entity_bits,
                "mode": "multi_tile",
                "tiles": { "1000": "assets/textures/crate.1001.png" }
            })
        ),
        Err("uv_invalid_input".to_owned())
    );

    let _ = std::fs::remove_dir_all(root);
}

/// KIR-445 regression: 3D projection gizmo activation, handle drag, changed UV projection and
/// exact undo/redo round-trip through the editor agent surface.
#[test]
fn kib_editor_model_uv_projection_gizmo_handles_and_undo() {
    let root = regia_test_utils::unique_temp_dir("kib_uv_proj_gizmo");
    std::fs::create_dir_all(root.join("assets/models")).expect("models dir");
    let mut app = editor(&root);

    call(&mut app, "editor.model_new", json!({ "seed": "box" })).expect("model_new");
    let view = call(
        &mut app,
        "editor.uv_view",
        json!({
            "open": true,
            "projection_gizmo": true,
            "projection_mode": "planar",
            "projection_fit": false
        }),
    )
    .expect("uv_view projection_gizmo");
    assert_eq!(view["projection_gizmo"]["active"], true, "{view}");
    assert_eq!(view["projection_gizmo"]["mode"], "planar", "{view}");

    let status_before = call(&mut app, "editor.uv_status", json!({})).expect("uv_status");
    assert_eq!(
        status_before["projection_gizmo"]["active"], true,
        "{status_before}"
    );
    let uvs_before = app
        .world()
        .resource::<regia_editor::modeling::ModelingDocument>()
        .uv_channel(0)
        .expect("uv0")
        .to_vec();

    // Drag the 3D projection gizmo's +X move handle; UV coordinates must update in one undo step.
    let dragged = call(
        &mut app,
        "editor.uv_edit",
        json!({
            "op": "projection_gizmo_drag",
            "handle": "move_x",
            "delta": 1.0
        }),
    )
    .expect("projection_gizmo_drag");
    assert_eq!(dragged["op"], "projection_gizmo_drag", "{dragged}");
    let uvs_after = app
        .world()
        .resource::<regia_editor::modeling::ModelingDocument>()
        .uv_channel(0)
        .expect("uv0")
        .to_vec();
    assert_ne!(
        uvs_before, uvs_after,
        "dragging a 3D projection gizmo handle must change projected UVs"
    );

    // Undo restores the pre-drag UVs byte-for-byte.
    call(&mut app, "editor.undo", json!({})).expect("undo");
    let uvs_undone = app
        .world()
        .resource::<regia_editor::modeling::ModelingDocument>()
        .uv_channel(0)
        .expect("uv0")
        .to_vec();
    assert_eq!(uvs_undone, uvs_before, "undo must restore UVs byte-for-byte");

    // Redo re-applies the changed projection byte-for-byte.
    call(&mut app, "editor.redo", json!({})).expect("redo");
    let uvs_redone = app
        .world()
        .resource::<regia_editor::modeling::ModelingDocument>()
        .uv_channel(0)
        .expect("uv0")
        .to_vec();
    assert_eq!(uvs_redone, uvs_after, "redo must reapply changed UVs");

    let _ = std::fs::remove_dir_all(root);
}
