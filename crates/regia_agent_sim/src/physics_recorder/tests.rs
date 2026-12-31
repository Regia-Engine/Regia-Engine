// SPDX-License-Identifier: MPL-2.0
#![cfg(test)]
//! Recorder method tests: start/stop/status, seek and inspect, the query list, and every
//! bracketed error code.

use std::time::Duration;

use regia_app::{FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_physics::recorder::{QueryHit, QueryRecord, RecordedQueryKind};
use regia_physics::{Collider, ColliderShape, RigidBody, Velocity};
use regia_scene::Transform;
use serde_json::{Value, json};

use super::*;

fn app(with_recorder: bool) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin));
    if with_recorder {
        app.add_plugins(regia_physics::PhysicsRecorderPlugin);
    }
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            ..Collider::default()
        },
    ));
    app
}

fn ball(app: &mut App, at: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.5 },
                ..Collider::default()
            },
            Velocity::default(),
        ))
        .id()
}

fn frames(app: &App) -> usize {
    app.world().resource::<PhysicsRecorder>().status().frames
}

/// Updates until at least `n` more frames were captured.
fn record_frames(app: &mut App, n: usize) {
    let target = frames(app) + n;
    for _ in 0..(n * 4 + 8) {
        if frames(app) >= target {
            return;
        }
        app.update();
    }
    panic!("captured {} of {target} frames", frames(app));
}

fn ok(result: Result<Value, RpcError>) -> Value {
    result.unwrap_or_else(|e| panic!("unexpected error: {} ({:?})", e.message, e.data))
}

fn err_message(result: Result<Value, RpcError>) -> String {
    match result {
        Ok(v) => panic!("expected an error, got {v}"),
        Err(e) => e.message,
    }
}

#[test]
fn record_seek_and_read_a_pose() {
    let mut app = app(true);
    let b = ball(&mut app, Vec3::new(0.0, 3.0, 0.0));
    let started = ok(record_start(app.world_mut(), &json!({"source": "test"})));
    assert_eq!(started["state"], "recording");
    record_frames(&mut app, 30);
    let stopped = ok(record_stop(app.world_mut(), &json!({})));
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["stop_reason"], "user");
    let status = ok(record_status(app.world_mut(), &json!({})));
    let first = status["first_step"].as_u64().expect("first step");
    let last = status["last_step"].as_u64().expect("last step");
    assert!(last >= first + 29, "{status}");

    let early = ok(capture_seek(app.world_mut(), &json!({"step": first})));
    let late = ok(capture_seek(app.world_mut(), &json!({"step": last})));
    let y = |frame: &Value| {
        frame["bodies"]
            .as_array()
            .expect("bodies")
            .iter()
            .find(|body| body["entity"] == json!(b.to_bits()))
            .and_then(|body| body["translation"][1].as_f64())
            .expect("the ball is recorded")
    };
    assert!(
        y(&late) < y(&early),
        "the ball falls: {} -> {}",
        y(&early),
        y(&late)
    );

    // The recorded pose matches the live body after the last step, bit for bit.
    let physics = app.world().resource::<regia_physics::PhysicsWorld>();
    let live = physics
        .body_handles()
        .into_iter()
        .find(|&body| physics.body_is_dynamic(body))
        .and_then(|body| physics.body_pose(body))
        .map(|(translation, _)| translation.y)
        .expect("the live ball");
    assert_eq!((y(&late) as f32).to_bits(), live.to_bits());

    let inspected = ok(capture_query(
        app.world_mut(),
        &json!({"step": last, "entity": b.to_bits()}),
    ));
    assert_eq!(inspected["body"]["kind"], "dynamic");
    assert_eq!(inspected["shape"]["shape"], "Ball");
}

#[test]
fn channels_and_cap_are_validated() {
    let mut app = app(true);
    assert!(
        err_message(record_start(
            app.world_mut(),
            &json!({"channels": ["bodies", "sound"]})
        ))
        .starts_with("[record_unknown_channel]")
    );
    assert!(
        err_message(record_start(app.world_mut(), &json!({"channels": [3]})))
            .starts_with("[record_bad_channels]")
    );
    assert!(
        err_message(record_start(app.world_mut(), &json!({"cap_bytes": 10}))).starts_with("[record_bad_cap]")
    );
    let started = ok(record_start(
        app.world_mut(),
        &json!({"channels": ["bodies", "queries"], "cap_bytes": 65536}),
    ));
    assert_eq!(started["channels"], json!(["bodies", "queries"]));
    assert_eq!(started["cap_bytes"], 65536);
}

#[test]
fn stop_without_a_capture_and_seek_errors() {
    let mut app = app(true);
    assert!(err_message(record_stop(app.world_mut(), &json!({}))).starts_with("[record_not_running]"));
    assert!(err_message(capture_seek(app.world_mut(), &json!({"step": 1}))).starts_with("[capture_empty]"));
    ball(&mut app, Vec3::new(0.0, 2.0, 0.0));
    ok(record_start(app.world_mut(), &json!({})));
    record_frames(&mut app, 3);
    ok(record_stop(app.world_mut(), &json!({})));
    assert!(
        err_message(capture_seek(app.world_mut(), &json!({"step": 1_000_000})))
            .starts_with("[capture_step_out_of_range]")
    );
    assert!(
        err_message(capture_seek(app.world_mut(), &json!({"step": 1, "segment": 7})))
            .starts_with("[capture_bad_segment]")
    );
    assert!(
        err_message(capture_query(app.world_mut(), &json!({"step": 1}))).starts_with("[capture_bad_target]")
    );
    assert!(
        err_message(capture_list_queries(app.world_mut(), &json!({"kind": "beam"})))
            .starts_with("[capture_bad_query_kind]")
    );
    let missing = capture_seek(app.world_mut(), &json!({}));
    assert!(missing.is_err());
}

#[test]
fn missing_plugin_is_not_found_with_a_hint() {
    let mut app = app(false);
    for result in [
        record_start(app.world_mut(), &json!({})),
        record_stop(app.world_mut(), &json!({})),
        record_status(app.world_mut(), &json!({})),
        capture_seek(app.world_mut(), &json!({"step": 1})),
    ] {
        let e = result.expect_err("no recorder");
        assert_eq!(e.data.as_ref().and_then(|d| d.get("code")), Some(&json!("F0003")));
        assert!(e.message.starts_with("[record_no_plugin]"), "{}", e.message);
    }
}

#[test]
fn list_queries_filters_by_kind_tag_and_hit() {
    let mut app = app(true);
    let b = ball(&mut app, Vec3::new(0.0, 2.0, 0.0));
    ok(record_start(
        app.world_mut(),
        &json!({"channels": ["bodies", "queries"]}),
    ));
    record_frames(&mut app, 2);
    {
        let mut recorder = app.world_mut().resource_mut::<PhysicsRecorder>();
        recorder.record_query_with(|| QueryRecord {
            kind: RecordedQueryKind::Ray,
            tag: "ai.sight".into(),
            origin: Vec3::ZERO,
            direction: Vec3::X,
            max_distance: 10.0,
            filter_mask: u32::MAX,
            hits: vec![QueryHit {
                entity: Some(b),
                point: Vec3::X,
                normal: -Vec3::X,
                distance: 1.0,
            }],
        });
        recorder.record_query_with(|| QueryRecord {
            kind: RecordedQueryKind::Overlap,
            tag: "weapon.splash".into(),
            origin: Vec3::ZERO,
            direction: Vec3::ZERO,
            max_distance: 0.0,
            filter_mask: 1,
            hits: Vec::new(),
        });
    }
    ok(record_stop(app.world_mut(), &json!({})));
    let all = ok(capture_list_queries(app.world_mut(), &json!({})));
    assert_eq!(all["total"], 2);
    let rays = ok(capture_list_queries(app.world_mut(), &json!({"kind": "ray"})));
    assert_eq!(rays["total"], 1);
    assert_eq!(rays["queries"][0]["tag"], "ai.sight");
    let misses = ok(capture_list_queries(app.world_mut(), &json!({"hit": false})));
    assert_eq!(misses["queries"][0]["tag"], "weapon.splash");
    let by_tag = ok(capture_list_queries(app.world_mut(), &json!({"tag": "weapon."})));
    assert_eq!(by_tag["total"], 1);
    let step = all["queries"][0]["step"].clone();
    let tagged = ok(capture_query(
        app.world_mut(),
        &json!({"step": step, "query_tag": "ai.sight"}),
    ));
    assert_eq!(tagged["queries"][0]["hits"][0]["entity"], json!(b.to_bits()));
}

#[test]
fn capture_seek_returns_bodies_sorted_by_entity() {
    let mut app = app(true);
    let e1 = app.world_mut().spawn_empty().id();
    let e2 = app.world_mut().spawn_empty().id();
    let (lo, hi) = if e1.to_bits() < e2.to_bits() {
        (e1, e2)
    } else {
        (e2, e1)
    };
    app.world_mut().entity_mut(hi).insert((
        Transform::from_translation(Vec3::new(-1.0, 2.0, 0.0)),
        RigidBody::dynamic(),
        Collider {
            shape: ColliderShape::Sphere { radius: 0.5 },
            ..Collider::default()
        },
        Velocity::default(),
    ));
    app.update();
    app.update();
    app.world_mut().entity_mut(lo).insert((
        Transform::from_translation(Vec3::new(1.0, 2.0, 0.0)),
        RigidBody::dynamic(),
        Collider {
            shape: ColliderShape::Sphere { radius: 0.5 },
            ..Collider::default()
        },
        Velocity::default(),
    ));
    app.update();
    app.update();

    ok(record_start(app.world_mut(), &json!({"source": "sorted"})));
    record_frames(&mut app, 2);
    ok(record_stop(app.world_mut(), &json!({})));
    let status = ok(record_status(app.world_mut(), &json!({})));
    let step = status["last_step"].as_u64().expect("last step");
    let frame = ok(capture_seek(app.world_mut(), &json!({"step": step})));
    let ids: Vec<u64> = frame["bodies"]
        .as_array()
        .expect("bodies")
        .iter()
        .map(|b| b["entity"].as_u64().expect("entity id"))
        .collect();
    assert!(ids.len() >= 3, "{ids:?}");
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "capture_seek bodies not sorted by entity: {ids:?}"
    );
}

#[test]
fn capture_file_opens_on_another_world_and_refuses_a_truncated_file() {
    let mut host = app(true);
    let _ = ball(&mut host, Vec3::new(0.0, 2.0, 0.0));
    ok(record_start(host.world_mut(), &json!({"source": "file"})));
    record_frames(&mut host, 2);
    ok(record_stop(host.world_mut(), &json!({})));
    let dir = regia_test_utils::unique_temp_dir("physrec_agent");
    let path = dir.join("capture.physrec");
    let saved = ok(capture_save(
        host.world_mut(),
        &json!({"path": path.display().to_string()}),
    ));
    assert!(saved["frames"].as_u64().unwrap_or(0) >= 2);

    let mut other = app(true);
    let opened = ok(capture_open(
        other.world_mut(),
        &json!({"path": path.display().to_string()}),
    ));
    assert_eq!(opened["state"], "stopped");
    assert!(opened["frames"].as_u64().unwrap_or(0) >= 2);
    let step = opened["first_step"].clone();
    let sought = ok(capture_seek(other.world_mut(), &json!({"step": step})));
    assert!(sought["bodies"].as_array().is_some());

    let missing = err_message(capture_open(
        other.world_mut(),
        &json!({"path": dir.join("missing.physrec").display().to_string()}),
    ));
    assert!(missing.contains("[capture_open_io]"), "{missing}");
    let empty_path = err_message(capture_save(other.world_mut(), &json!({"path": ""})));
    assert!(empty_path.contains("[capture_bad_path]"), "{empty_path}");

    let bad = dir.join("cut.physrec");
    let bytes = std::fs::read(&path).expect("read saved");
    let tmp = dir.join("cut.physrec.tmp");
    std::fs::write(&tmp, &bytes[..4]).expect("write cut");
    std::fs::rename(&tmp, &bad).expect("rename cut");
    let refused = err_message(capture_open(
        other.world_mut(),
        &json!({"path": bad.display().to_string()}),
    ));
    assert!(
        refused.contains("[physrec_truncated]") || refused.contains("[physrec_corrupt]"),
        "{refused}"
    );

    let mut bare = app(false);
    let no = err_message(capture_open(
        bare.world_mut(),
        &json!({"path": path.display().to_string()}),
    ));
    assert!(no.contains("[record_no_plugin]"), "{no}");
    // Even with a missing path, a world without PhysicsRecorderPlugin reports record_no_plugin.
    let no_missing = capture_open(
        bare.world_mut(),
        &json!({"path": dir.join("does-not-exist.physrec").display().to_string()}),
    )
    .expect_err("no plugin");
    assert_eq!(
        no_missing.data.as_ref().and_then(|d| d.get("code")),
        Some(&json!("F0003"))
    );
    assert!(
        no_missing.message.starts_with("[record_no_plugin]"),
        "{}",
        no_missing.message
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A capture is saved and opened under the project, the temp directory or an output root only.
#[test]
fn a_capture_path_outside_the_project_is_refused() {
    use crate::path_testing as testing;
    let root = regia_test_utils::unique_temp_dir("physrec-outside");
    let mut app = app(true);
    app.insert_resource(crate::AgentSettings {
        project_dir: Some(root.clone()),
    });
    ball(&mut app, Vec3::new(0.0, 3.0, 0.0));
    ok(record_start(app.world_mut(), &json!({})));
    record_frames(&mut app, 2);
    ok(record_stop(app.world_mut(), &json!({})));
    let outside = testing::outside_file();
    // Below a file, so nothing can be created there.
    let error = capture_save(
        app.world_mut(),
        &json!({ "path": outside.join("a.physrec").display().to_string() }),
    )
    .expect_err("save");
    assert_eq!(testing::reason(&error), "path_outside_project", "{error:?}");
    let error =
        capture_open(app.world_mut(), &json!({ "path": outside.display().to_string() })).expect_err("open");
    assert_eq!(testing::reason(&error), "path_outside_project", "{error:?}");
    // A relative path is the project's, not the working directory's.
    ok(capture_save(app.world_mut(), &json!({ "path": "a.physrec" })));
    assert!(root.join("a.physrec").is_file());
    ok(capture_open(app.world_mut(), &json!({ "path": "a.physrec" })));
    let _ = std::fs::remove_dir_all(&root);
}

/// The open runs on the app thread: a FIFO is refused, not waited on.
#[cfg(unix)]
#[test]
fn a_capture_that_is_a_fifo_is_an_io_error() {
    use crate::path_testing as testing;
    let root = regia_test_utils::unique_temp_dir("physrec-fifo");
    testing::fifo(&root.join("a.physrec"));
    let path = root.join("a.physrec").display().to_string();
    let message =
        testing::answers(move || err_message(capture_open(app(true).world_mut(), &json!({ "path": path }))));
    assert!(message.contains("[capture_open_io]"), "{message}");
    let _ = std::fs::remove_dir_all(&root);
}
