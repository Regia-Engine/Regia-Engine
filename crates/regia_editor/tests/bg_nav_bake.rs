// SPDX-License-Identifier: MPL-2.0
//! SP-15 acceptance against the existing ADR-7664/8594 background preview implementation.
//! Channels and a step counter hold the real builder; no clock or GPU is needed.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};

use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::nav_preview::{NavBaker, NavPreviewJob};
use regia_nav::{NavMesh, NavMeshBuilder};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<regia_editor::command::UndoStack>()
        .init_resource::<regia_editor::selection::Selection>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app
}

fn floor(world: &mut World, half: f32) {
    let transform = Transform::from_translation(Vec3::new(0.0, -0.1, 0.0));
    world.spawn((
        transform,
        GlobalTransform(transform.compute_affine()),
        regia_physics::RigidBody::static_body(),
        regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::new(half, 0.1, half),
            },
            ..regia_physics::Collider::default()
        },
    ));
}

fn enqueue(
    inbox: &crossbeam_channel::Sender<Inbound>,
    id: u64,
    method: &str,
    params: Value,
) -> crossbeam_channel::Receiver<Response> {
    let (reply, response) = crossbeam_channel::bounded(1);
    inbox
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(id)),
                method: method.into(),
                params,
            },
            reply,
        })
        .expect("test inbox open");
    response
}

fn result(response: &crossbeam_channel::Receiver<Response>) -> Value {
    let response = response.try_recv().expect("reply in the same drain");
    assert!(response.error.is_none(), "{:?}", response.error);
    response.result.expect("result")
}

#[test]
fn bg_bake_does_not_block_the_edit_queue() {
    let root = regia_test_utils::unique_temp_dir("bg_nav_edit_queue");
    let mut app = app();
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.finish_plugins();
    app.update();
    floor(app.world_mut(), 4.0);
    let steps = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&steps);
    let (entered_tx, entered) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    app.insert_resource(NavBaker(Arc::new(move |params, triangles| {
        counted.store(1, Ordering::SeqCst);
        entered_tx.send(()).map_err(|e| e.to_string())?;
        gate.lock()
            .map_err(|e| e.to_string())?
            .recv()
            .map_err(|e| e.to_string())?;
        let mesh = NavMeshBuilder::new(params.clone())
            .build(triangles)
            .map_err(|e| e.to_string())?;
        counted.store(2, Ordering::SeqCst);
        Ok(mesh)
    })));
    let (send, inbox) = crossbeam_channel::unbounded();
    app.insert_resource(regia_agent::AgentInbox(inbox));
    let bake = enqueue(
        &send,
        1,
        "editor.nav_preview",
        json!({"action":"build", "async":true}),
    );
    let edit = enqueue(&send, 2, "editor.spawn", json!({"name":"Edited during bake"}));
    app.update();
    let started = result(&bake);
    assert!(started["job"].as_str().is_some());
    entered.recv().expect("worker entered build step");
    assert!(result(&edit)["entity"].as_u64().is_some());
    assert_eq!(
        app.world()
            .resource::<regia_editor::command::UndoStack>()
            .undo_depth(),
        1
    );
    assert_eq!(
        steps.load(Ordering::SeqCst),
        1,
        "edit completed before final bake step 2"
    );
    assert!(!app.world().contains_resource::<NavMesh>());
    // Frame polling also stays live while the worker is held.
    for _ in 0..3 {
        regia_editor::editor_jobs::tick(app.world_mut());
    }
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    release.send(()).expect("release worker");
    app.world_mut().resource_mut::<NavPreviewJob>().job.wait();
    regia_editor::editor_jobs::tick(app.world_mut());
    assert_eq!(steps.load(Ordering::SeqCst), 2);
    assert!(!app.world().resource::<NavMesh>().polys.is_empty());
    drop(app);
    std::fs::remove_dir_all(root).expect("clean test project");
}

// The preview has no disk format: compare deterministic bytes of its public navigation data.
fn mesh_bytes(mesh: &NavMesh) -> Vec<u8> {
    serde_json::to_vec(&(
        &mesh.polys,
        &mesh.off_mesh_links,
        mesh.min,
        mesh.max,
        [
            mesh.config.cell_size,
            mesh.config.cell_height,
            mesh.config.border_size,
            mesh.config.agent.radius,
            mesh.config.agent.height,
            mesh.config.agent.max_climb,
            mesh.config.agent.max_slope,
        ],
        mesh.region_count,
        mesh.contours
            .iter()
            .map(|contour| (contour.region, &contour.loops))
            .collect::<Vec<_>>(),
        mesh.layer_count(),
        mesh.area_costs().changed().collect::<Vec<_>>(),
    ))
    .expect("mesh data serializes")
}

#[test]
fn bg_bake_result_matches_blocking() {
    for (half, level_settings) in [(4.0, false), (7.0, true)] {
        let mut app = app();
        floor(app.world_mut(), half);
        if level_settings {
            app.insert_resource(regia_scene::streaming::LevelStreaming {
                nav: Some(regia_scene::streaming::StreamNavCook {
                    cell_size: 0.4,
                    agent_radius: 0.6,
                    ..regia_scene::streaming::StreamNavCook::default()
                }),
                ..regia_scene::streaming::LevelStreaming::default()
            });
        }
        let (_, handler) = app
            .world()
            .resource::<regia_agent::extension::AgentExtension>()
            .method("editor.nav_preview")
            .expect("registered");
        let blocking = handler(app.world_mut(), &json!({"action":"build"})).expect("blocking bake");
        assert_eq!(blocking["active"], true);
        assert_eq!(
            blocking["settings"],
            if level_settings {
                "level_streaming"
            } else {
                "default"
            }
        );
        let bytes = mesh_bytes(app.world().resource::<NavMesh>());
        handler(app.world_mut(), &json!({"action":"clear"})).expect("clear");
        handler(app.world_mut(), &json!({"action":"build", "async":true})).expect("background bake");
        app.world_mut().resource_mut::<NavPreviewJob>().job.wait();
        regia_editor::editor_jobs::tick(app.world_mut());
        assert_eq!(mesh_bytes(app.world().resource::<NavMesh>()), bytes);
        // The job-less blocking API must agree too.
        regia_editor::nav_preview::build(app.world_mut()).expect("blocking tool bake");
        assert_eq!(mesh_bytes(app.world().resource::<NavMesh>()), bytes);
    }
}

#[test]
fn nav_preview_too_large_still_refuses() {
    for asynchronous in [false, true] {
        let mut app = app();
        floor(app.world_mut(), 100_000.0);
        let bakes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&bakes);
        app.insert_resource(NavBaker(Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err("must refuse before building".into())
        })));
        let (_, handler) = app
            .world()
            .resource::<regia_agent::extension::AgentExtension>()
            .method("editor.nav_preview")
            .expect("registered");
        let error = handler(app.world_mut(), &json!({"action":"build", "async":asynchronous}))
            .expect_err("ADR-7630 refusal");
        assert_eq!(
            error.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("nav_preview_too_large")
        );
        assert_eq!(bakes.load(Ordering::SeqCst), 0);
        assert!(!app.world().contains_resource::<NavPreviewJob>());
        assert!(!app.world().contains_resource::<NavMesh>());
    }
}
