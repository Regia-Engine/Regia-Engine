// SPDX-License-Identifier: MPL-2.0
//! Polygon-modeling documents and their GLB export through the real agent dispatcher (spec 127
//! § 10, § 11, ADR-13239).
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

/// FX-11 / P-232: `editor.model_new`, `editor.model_status` and `editor.model_export` by name
/// through the dispatcher. The export job ends `done` with `{ out, entity, triangles, collider }`
/// (polled with `agent.job_status`), a second export to the same path is `model_existing_file`,
/// and the file re-opens with `editor.model_new { seed: from_asset }` to the same triangle count.
#[test]
fn polygon_modeling_methods_export_and_reopen_through_the_dispatcher() {
    let root = regia_test_utils::unique_temp_dir("polygon_modeling_agent");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    let mut app = editor(&root);

    assert_eq!(
        call(&mut app, "editor.model_status", json!({})),
        Err("model_no_document".to_owned())
    );
    assert_eq!(
        call(&mut app, "editor.model_new", json!({ "seed": "pyramid" })),
        Err("model_invalid_input".to_owned())
    );
    let new = call(
        &mut app,
        "editor.model_new",
        json!({ "seed": "rounded_box", "size": [1.0, 2.0, 0.5] }),
    )
    .expect("model_new");
    let triangles = new["triangles"].as_u64().expect("triangles");
    assert!(triangles > 0, "{new}");
    let status = call(&mut app, "editor.model_status", json!({})).expect("model_status");
    assert_eq!(status["doc"], new["doc"]);
    assert_eq!(status["triangles"], json!(triangles));
    assert_eq!(status["dirty"], false);
    assert_eq!(status["export"], Value::Null);
    assert_eq!(status["exporting"], Value::Null);

    assert_eq!(
        call(
            &mut app,
            "editor.model_export",
            json!({ "out": "levels/column.glb" })
        ),
        Err("model_invalid_input".to_owned())
    );
    let job = call(
        &mut app,
        "editor.model_export",
        json!({ "out": "assets/models/column.glb" }),
    )
    .expect("model_export");
    let job = job["job"].as_str().expect("job id").to_owned();
    assert!(job.starts_with("model:"), "{job}");
    regia_editor::modeling_export::wait_for_worker(app.world_mut());
    regia_editor::modeling_export::tick(app.world_mut());
    let ended = call(&mut app, "agent.job_status", json!({ "job": job })).expect("job_status");
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"]["out"], "assets/models/column.glb");
    assert_eq!(ended["result"]["triangles"], json!(triangles));
    assert_eq!(ended["result"]["entity"], Value::Null);
    assert_eq!(ended["result"]["collider"], false);
    assert!(root.join("assets/models/column.glb").is_file());
    let status = call(&mut app, "editor.model_status", json!({})).expect("model_status");
    assert_eq!(status["export"], "assets/models/column.glb");

    assert_eq!(
        call(
            &mut app,
            "editor.model_export",
            json!({ "out": "assets/models/column.glb" })
        ),
        Err("model_existing_file".to_owned())
    );
    let reopened = call(
        &mut app,
        "editor.model_new",
        json!({ "seed": "from_asset", "asset": "assets/models/column.glb" }),
    )
    .expect("reopen");
    assert_eq!(reopened["triangles"], json!(triangles));
    assert_ne!(reopened["doc"], new["doc"], "a new document has a new id");
    let _ = std::fs::remove_dir_all(root);
}

/// FX-11 / P-232: `editor.model_select`, `editor.model_edit` and `editor.model_close` by name
/// through the dispatcher. A face extrude is one undo step (`editor.undo` restores the triangle
/// count), an out-of-range face is `model_bad_selection`, an unknown op is `model_invalid_input`,
/// and a dirty document closes only with `discard`.
#[test]
fn polygon_modeling_select_edit_close_through_the_dispatcher() {
    let root = regia_test_utils::unique_temp_dir("polygon_modeling_edit_agent");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    let mut app = editor(&root);
    assert_eq!(
        call(&mut app, "editor.model_close", json!({})),
        Err("model_no_document".to_owned())
    );
    let new = call(&mut app, "editor.model_new", json!({ "seed": "box" })).expect("model_new");
    let triangles = new["triangles"].as_u64().expect("triangles");

    let selected = call(
        &mut app,
        "editor.model_select",
        json!({ "mode": "face", "faces": [0, 1] }),
    )
    .expect("model_select");
    assert_eq!(
        selected,
        json!({ "mode": "face", "selected": 2, "stopped": null })
    );
    assert_eq!(
        call(
            &mut app,
            "editor.model_select",
            json!({ "mode": "face", "faces": [triangles] })
        ),
        Err("model_bad_selection".to_owned())
    );
    assert_eq!(
        call(&mut app, "editor.model_edit", json!({ "op": "twist" })),
        Err("model_invalid_input".to_owned())
    );

    let edited = call(
        &mut app,
        "editor.model_edit",
        json!({ "op": "extrude_faces", "distance": 0.25 }),
    )
    .expect("model_edit");
    assert_eq!(edited["op"], "extrude_faces");
    let grown = edited["triangles"].as_u64().expect("triangles");
    assert!(grown > triangles, "{edited}");
    let status = call(&mut app, "editor.model_status", json!({})).expect("model_status");
    assert_eq!(status["triangles"], json!(grown));
    assert_eq!(status["dirty"], true);

    call(&mut app, "editor.undo", json!({})).expect("undo");
    let status = call(&mut app, "editor.model_status", json!({})).expect("model_status");
    assert_eq!(
        status["triangles"],
        json!(triangles),
        "one undo step reverts the extrude"
    );

    call(&mut app, "editor.redo", json!({})).expect("redo");
    assert_eq!(
        call(&mut app, "editor.model_close", json!({})),
        Err("model_invalid_input".to_owned())
    );
    assert_eq!(
        call(&mut app, "editor.model_close", json!({ "discard": true })),
        Ok(json!({}))
    );
    assert_eq!(
        call(&mut app, "editor.model_status", json!({})),
        Err("model_no_document".to_owned())
    );
    let _ = std::fs::remove_dir_all(root);
}

/// FX-11 / P-232 (spec 127 § 15): the "arcade column" headless agent script — rounded box base,
/// one loop cut, a four-edge bevel, a top-face extrude with a material slot change, a plane cut,
/// planar UV projection, export to GLB with a collider, and round-trip reopen verifying welded
/// form equality, triangle count and deterministic welded hash. Driven strictly through
/// `editor.model_*` and `agent.job_status` calls.
#[test]
fn arcade_column_script_round_trips_and_pins_welded_hash() {
    const EXPECTED_TRIANGLES: u64 = 910;
    const EXPECTED_WELDED_HASH: &str = "af332e76f9a5ffb45d6cc0f6ee544b4d416fa564b88d938395b1d307680e6ee4";

    let root = regia_test_utils::unique_temp_dir("arcade_column_agent");
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    let mut app = editor(&root);

    // 1. Seed a rounded box base.
    let seeded = call(
        &mut app,
        "editor.model_new",
        json!({ "seed": "rounded_box", "size": [1.0, 2.0, 1.0] }),
    )
    .expect("model_new");
    assert!(seeded["triangles"].as_u64().unwrap_or(0) > 0);

    // 2. One loop cut across a closed quad ring.
    let cut = call(
        &mut app,
        "editor.model_edit",
        json!({ "op": "loop_cut", "edge": [1, 2], "t": 0.5, "cuts": 1 }),
    )
    .expect("loop_cut");
    assert_eq!(cut["report"]["stopped"], false);

    // 3. Four-edge bevel.
    call(
        &mut app,
        "editor.model_edit",
        json!({
            "op": "bevel_edges",
            "edges": [[0, 1], [9, 10], [2, 486], [11, 487]],
            "width": 0.01,
            "segments": 1
        }),
    )
    .expect("bevel_edges");

    // 4. Top-face extrude with material slot 1 (material slot change).
    let top_faces: Vec<u32> = [316..=327, 332..=343, 348..=359, 364..=375, 380..=391, 396..=407]
        .into_iter()
        .flatten()
        .collect();
    call(
        &mut app,
        "editor.model_edit",
        json!({
            "op": "extrude_faces",
            "faces": top_faces,
            "offset": [0.0, 0.35, 0.0],
            "material": 1
        }),
    )
    .expect("extrude_faces");

    // 5. Plane cut with cap material slot 2.
    call(
        &mut app,
        "editor.model_edit",
        json!({
            "op": "plane_cut",
            "normal": [0.0, 1.0, 0.0],
            "offset": 1.15,
            "material": 2
        }),
    )
    .expect("plane_cut");

    // 6. Planar UV projection.
    call(
        &mut app,
        "editor.model_edit",
        json!({ "op": "uv_project", "mode": "x", "scale": 1.0 }),
    )
    .expect("uv_project");

    let expected_form = regia_asset_pipeline::modeling_document::ModelWeldedForm::of(
        app.world()
            .resource::<regia_editor::modeling::ModelingDocument>()
            .mesh(),
    );
    assert_eq!(expected_form.triangles.len() as u64, EXPECTED_TRIANGLES);
    assert_eq!(expected_form.hash(), EXPECTED_WELDED_HASH);

    // 7. Export to GLB with collider.
    let job = call(
        &mut app,
        "editor.model_export",
        json!({ "out": "assets/models/arcade_column.glb", "collider": true }),
    )
    .expect("model_export");
    let job = job["job"].as_str().expect("job id").to_owned();
    regia_editor::modeling_export::wait_for_worker(app.world_mut());
    regia_editor::modeling_export::tick(app.world_mut());
    let ended = call(&mut app, "agent.job_status", json!({ "job": job })).expect("job_status");
    assert_eq!(ended["state"], "done", "{ended}");
    assert_eq!(ended["result"]["triangles"], json!(EXPECTED_TRIANGLES));
    assert_eq!(ended["result"]["collider"], true);
    assert!(ended["result"]["entity"].as_u64().is_some());
    assert!(root.join("assets/models/arcade_column.glb").is_file());
    assert!(root.join("assets/models/arcade_column.glb.meta").is_file());

    // 8. Reopen from asset and verify welded-form equality, multi-material slots, and pinned hash.
    let reopened = call(
        &mut app,
        "editor.model_new",
        json!({ "seed": "from_asset", "asset": "assets/models/arcade_column.glb" }),
    )
    .expect("reopen");
    assert_eq!(reopened["triangles"], json!(EXPECTED_TRIANGLES));
    let status = call(&mut app, "editor.model_status", json!({})).expect("status");
    assert_eq!(status["has_uvs"], true);
    assert_eq!(status["materials"], json!([0, 1, 2]));
    let reopened_form = regia_asset_pipeline::modeling_document::ModelWeldedForm::of(
        app.world()
            .resource::<regia_editor::modeling::ModelingDocument>()
            .mesh(),
    );
    assert_eq!(reopened_form, expected_form);
    assert_eq!(reopened_form.hash(), EXPECTED_WELDED_HASH);

    let _ = std::fs::remove_dir_all(root);
}
