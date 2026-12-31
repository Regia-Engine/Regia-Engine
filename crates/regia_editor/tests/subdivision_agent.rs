// SPDX-License-Identifier: MPL-2.0
//! Subdivision session operations through the real agent dispatcher.
use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use serde_json::{Value, json};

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
            .into()),
        None => Ok(response.result.expect("result")),
    }
}
fn editor() -> (App, std::path::PathBuf) {
    let root = regia_test_utils::unique_temp_dir("subdivision_agent");
    std::fs::create_dir_all(&root).expect("project directory");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    regia_editor::agent_ext::install(app.world_mut());
    let level = regia_editor::level_io::new_level(app.world_mut());
    app.insert_resource(level);
    app.finish_plugins();
    app.update();
    (app, root)
}

#[test]
fn subdivision_crease_preview_undo_and_cage_isolation() {
    let (mut app, root) = editor();
    assert_eq!(
        call(&mut app, "editor.model_subdivision_preview", json!({})),
        Err("model_no_document".into())
    );
    call(
        &mut app,
        "editor.model_new",
        json!({"seed":"box","size":[2.,2.,2.]}),
    )
    .expect("cube");
    let cage = app
        .world()
        .resource::<regia_editor::modeling::ModelingDocument>()
        .mesh()
        .clone();
    let file = app
        .world()
        .resource::<regia_editor::modeling::ModelingDocument>()
        .to_file();
    let status = call(
        &mut app,
        "editor.model_subdivision",
        json!({"enabled":true,"level":2}),
    )
    .expect("modifier");
    assert_eq!(status["enabled"], true);
    let preview = call(
        &mut app,
        "editor.model_subdivision_preview",
        json!({"include_mesh":true}),
    )
    .expect("preview");
    assert_eq!(preview["quads"], 96);
    assert_eq!(preview["triangles"], 192);
    assert_eq!(preview["positions"].as_array().expect("positions").len(), 384);
    assert_eq!(preview["normals"].as_array().expect("normals").len(), 384);
    regia_editor::modeling::set_active(app.world_mut(), true);
    let first_draw = regia_editor::modeling::preview_mesh(app.world_mut()).expect("viewport preview");
    let second_draw = regia_editor::modeling::preview_mesh(app.world_mut()).expect("cached viewport");
    assert_eq!(first_draw.1.0.len(), 384);
    assert_eq!(first_draw.1.1.len(), 576);
    assert!(std::sync::Arc::ptr_eq(&first_draw.1, &second_draw.1));
    let preview2 = call(&mut app, "editor.model_subdivision_preview", json!({})).expect("cached");
    assert_eq!(preview2["mesh_hash"], preview["mesh_hash"]);
    call(
        &mut app,
        "editor.model_crease",
        json!({"edges":[[0,1]],"sharpness":"inf"}),
    )
    .expect("crease");
    let sharp = call(&mut app, "editor.model_subdivision_preview", json!({})).expect("sharp");
    assert_ne!(sharp["mesh_hash"], preview["mesh_hash"]);
    call(&mut app, "editor.undo", json!({})).expect("undo");
    let restored = call(&mut app, "editor.model_subdivision_preview", json!({})).expect("restored");
    assert_eq!(restored["mesh_hash"], preview["mesh_hash"]);
    call(&mut app, "editor.redo", json!({})).expect("redo");
    assert_eq!(
        call(&mut app, "editor.model_subdivision_preview", json!({})).expect("redone")["mesh_hash"],
        sharp["mesh_hash"]
    );
    let doc = app.world().resource::<regia_editor::modeling::ModelingDocument>();
    assert_eq!(doc.mesh(), &cage);
    assert_eq!(doc.to_file(), file);
    assert!(!doc.dirty());
    for params in [
        json!({"edges":[[0,900]],"sharpness":1}),
        json!({"edges":[[0,1]],"sharpness":-1}),
        json!({"sharpness":1}),
    ] {
        assert_eq!(
            call(&mut app, "editor.model_crease", params),
            Err("model_invalid_input".into())
        );
    }
    assert_eq!(
        call(&mut app, "editor.model_subdivision", json!({"level":5})),
        Err("model_invalid_input".into())
    );
    let before_invalid = call(&mut app, "editor.model_subdivision", json!({})).expect("current state");
    assert_eq!(
        call(
            &mut app,
            "editor.model_crease",
            json!({"edges":[[0,1],[0,900]],"vertices":[0],"sharpness":2}),
        ),
        Err("model_invalid_input".into())
    );
    assert_eq!(
        call(&mut app, "editor.model_subdivision", json!({})).expect("atomic refusal"),
        before_invalid
    );
    call(
        &mut app,
        "editor.model_crease",
        json!({"vertices":[0],"sharpness":"inf"}),
    )
    .expect("vertex crease");
    let pinned = call(
        &mut app,
        "editor.model_subdivision_preview",
        json!({"include_mesh":true}),
    )
    .expect("pinned preview");
    assert!(
        pinned["positions"]
            .as_array()
            .expect("positions")
            .contains(&json!(cage.positions[0]))
    );
    let cleared = call(
        &mut app,
        "editor.model_subdivision",
        json!({"clear_creases":true}),
    )
    .expect("clear creases");
    assert_eq!(cleared["edges"], json!([]));
    assert_eq!(cleared["vertices"], json!([]));
    assert_eq!(
        call(&mut app, "editor.model_subdivision_preview", json!({})).expect("smooth again")["mesh_hash"],
        preview["mesh_hash"]
    );
    let schema = call(&mut app, "agent.schema", json!({}))
        .expect("schema")
        .to_string();
    for method in [
        "editor.model_crease",
        "editor.model_subdivision",
        "editor.model_subdivision_preview",
    ] {
        assert!(schema.contains(method));
    }
    let guide = call(&mut app, "agent.guide", json!({"topic":"subdivision"})).expect("guide");
    assert!(guide.to_string().contains("editor.model_crease"));
    call(
        &mut app,
        "editor.model_new",
        json!({"seed":"box","size":[1.,1.,1.]}),
    )
    .expect("replacement");
    assert_eq!(
        call(&mut app, "editor.model_subdivision", json!({})).expect("new state")["enabled"],
        false
    );
    drop(app);
    std::fs::remove_dir_all(root).expect("remove test project");
}

#[test]
fn subdivision_checker_scale_rebuilds_only_the_display_cache() {
    let (mut app, root) = editor();
    call(
        &mut app,
        "editor.model_new",
        json!({"seed":"box","size":[2.,2.,2.]}),
    )
    .expect("cube");
    call(
        &mut app,
        "editor.model_subdivision",
        json!({"enabled":true,"level":1}),
    )
    .expect("modifier");
    regia_editor::modeling::set_active(app.world_mut(), true);
    let original = regia_editor::modeling::preview_mesh(app.world_mut()).expect("original display");
    let hash =
        call(&mut app, "editor.model_subdivision_preview", json!({})).expect("geometry hash")["mesh_hash"]
            .clone();
    call(
        &mut app,
        "editor.uv_view",
        json!({"checker_preview":true,"checker_tiles":8}),
    )
    .expect("checker");
    let scaled = regia_editor::modeling::preview_mesh(app.world_mut()).expect("scaled display");
    assert_ne!(original.0, scaled.0);
    assert_eq!(original.1.0.len(), scaled.1.0.len());
    for (old, new) in original.1.0.iter().zip(&scaled.1.0) {
        assert_eq!(new.position, old.position);
        assert_eq!(new.normal, old.normal);
        assert_eq!(new.uv, old.uv.map(|x| x * 2.));
    }
    let cached = regia_editor::modeling::preview_mesh(app.world_mut()).expect("cached scaled display");
    assert!(std::sync::Arc::ptr_eq(&scaled.1, &cached.1));
    assert_eq!(
        call(&mut app, "editor.model_subdivision_preview", json!({})).expect("unchanged geometry")["mesh_hash"],
        hash
    );
    call(&mut app, "editor.uv_view", json!({"checker_preview":false})).expect("clear checker");
    let restored = regia_editor::modeling::preview_mesh(app.world_mut()).expect("restored display");
    for (old, new) in original.1.0.iter().zip(&restored.1.0) {
        assert_eq!(new.uv, old.uv);
    }
    drop(app);
    std::fs::remove_dir_all(root).expect("remove test project");
}

#[test]
fn closing_or_replacing_the_document_releases_the_derived_preview() {
    let (mut app, root) = editor();
    for close in [true, false] {
        call(
            &mut app,
            "editor.model_new",
            json!({"seed":"box","size":[2.,2.,2.]}),
        )
        .expect("cube");
        call(
            &mut app,
            "editor.model_subdivision",
            json!({"enabled":true,"level":1}),
        )
        .expect("modifier");
        regia_editor::modeling::set_active(app.world_mut(), true);
        let preview = regia_editor::modeling::preview_mesh(app.world_mut()).expect("preview");
        let released = std::sync::Arc::downgrade(&preview.1);
        drop(preview);
        if close {
            call(&mut app, "editor.model_close", json!({})).expect("close");
        } else {
            call(
                &mut app,
                "editor.model_new",
                json!({"seed":"box","size":[1.,1.,1.]}),
            )
            .expect("replace");
        }
        assert!(
            released.upgrade().is_none(),
            "derived preview must leave with its document"
        );
    }
    drop(app);
    std::fs::remove_dir_all(root).expect("remove test project");
}
