// SPDX-License-Identifier: MPL-2.0
//! `nav.bake` and `nav.bake_status` (ADR-8431).
//!
//! The bake returns a job id and builds off the calling thread. A second bake while that job
//! is still running is `bake_running`. Counts come back from `nav.bake_status`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_scene::level::{Level, LevelId, LevelLibrary, LoadMode};
use regia_scene::prelude::Transform;
use regia_scene::streaming::{LevelStreaming, StreamNavCook};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("nav-bake-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred"),
    }
}

fn code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app
}

fn open_floor(app: &mut App) {
    let id = LevelId(Guid::from_u128(1));
    app.world_mut().resource_mut::<LevelLibrary>().insert(Level {
        id,
        settings: Default::default(),
        scene: Default::default(),
    });
    regia_scene::level::open_level(app.world_mut(), id, LoadMode::Replace).expect("open level");
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.1, 0.0)),
        regia_physics::RigidBody::static_body(),
        regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::new(6.0, 0.1, 6.0),
            },
            ..Default::default()
        },
    ));
    let streaming = LevelStreaming {
        nav: Some(StreamNavCook {
            cell_size: 0.5,
            ..StreamNavCook::default()
        }),
        ..LevelStreaming::default()
    };
    app.world_mut().insert_resource(streaming);
}

fn hold(app: &mut App) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let hold = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    app.world_mut()
        .insert_resource(regia_agent::nav_bake::NavBakeHold {
            hold: Arc::clone(&hold),
            entered: Arc::clone(&entered),
        });
    (hold, entered)
}

fn wait_done(world: &mut World, job: &str) -> Value {
    let mut report = None;
    for _ in 0..20_000_000u32 {
        if let Ok(value) = call(world, "nav.bake_status", json!({ "job": job }))
            && value["state"] == "done"
        {
            report = Some(value);
            break;
        }
        std::hint::spin_loop();
    }
    report.expect("bake finished")
}

#[test]
fn nav_bake_method_runs_async_and_reports() {
    let mut app = app();
    let err = call(app.world_mut(), "nav.bake", json!({ "scope": "level" })).expect_err("no level");
    assert_eq!(code(&err), "no_level");

    open_floor(&mut app);
    let err = call(app.world_mut(), "nav.bake", json!({})).expect_err("missing scope");
    assert_eq!(code(&err), "bad_params");

    let (flag, _entered) = hold(&mut app);
    let started = call(app.world_mut(), "nav.bake", json!({ "scope": "level" })).expect("bake");
    assert_eq!(started["state"], "running");
    let job = started["job"].as_str().expect("job id").to_owned();
    assert!(job.starts_with("nav_bake:"), "{job}");

    flag.store(false, Ordering::Release);
    let done = wait_done(app.world_mut(), &job);
    assert_eq!(done["ok"], true);
    assert!(done["polys"].as_u64().unwrap_or(0) > 0, "{done}");
    assert!(done["tiles"].as_u64().unwrap_or(0) > 0, "{done}");
    assert!(done["triangles"].as_u64().unwrap_or(0) > 0, "{done}");
}

#[test]
fn a_second_bake_while_running_is_refused() {
    let mut app = app();
    open_floor(&mut app);
    let (flag, _entered) = hold(&mut app);
    let started = call(app.world_mut(), "nav.bake", json!({ "scope": "level" })).expect("first");
    assert_eq!(started["state"], "running");
    let job = started["job"].as_str().expect("job id").to_owned();

    let err = call(app.world_mut(), "nav.bake", json!({ "scope": "tiles" })).expect_err("second");
    assert_eq!(code(&err), "bake_running");

    flag.store(false, Ordering::Release);
    let done = wait_done(app.world_mut(), &job);
    assert_eq!(done["state"], "done");
}
