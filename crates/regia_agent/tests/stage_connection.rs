// SPDX-License-Identifier: MPL-2.0
//! A stage change keeps the agent server (ADR-11184): one WebSocket client asks for the next stage
//! with `stage.request`, watches `stage.current` until the change, and keeps talking to the next
//! stage on the same connection, through several changes; the advertised endpoint never moves (no
//! second listener). The app runs on the main thread with manual frames and changes stages with
//! `regia_app::stage::change_stage`, as the platform runner does; the frame cap only bounds a hang
//! and is never asserted against.
//!
//! `cargo test -p regia_agent --test stage_connection`

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use regia_agent::client::Client;
use regia_agent::endpoint;
use regia_app::prelude::*;
use regia_app::stage::{StageHooks, change_stage, install, take_request};
use serde_json::{Value, json};

/// Frames the main thread runs at most before it gives up on the client.
const FRAME_CAP: u64 = 2_000_000;
/// Stage changes the client asks for.
const CHANGES: u64 = 4;

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

fn stage_builder(project: PathBuf) -> impl FnMut(&str, &mut App) {
    move |_name: &str, app: &mut App| {
        app.add_plugins(MinimalPlugins)
            .insert_resource(regia_agent::AgentSettings {
                project_dir: Some(project.clone()),
            })
            .add_plugins(regia_agent::AgentPlugin)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    }
}

#[test]
fn one_connection_drives_several_stage_changes() {
    let project = regia_test_utils::unique_temp_dir("stage_connection");
    std::fs::create_dir_all(&project).expect("project dir");
    let agent_dir = endpoint::agent_dir(&project);
    // Plugin build binds the listener and atomically publishes the endpoint before returning.
    // Start the client afterwards, so readiness needs no wall-clock polling or sleeps.
    let mut build = stage_builder(project.clone());
    let mut app = App::new();
    install(&mut app, "menu", 0);
    build("menu", &mut app);
    app.finish_plugins();
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let client_thread = std::thread::Builder::new()
        .name("stage-connection-client".into())
        .spawn(move || {
            let (advertised, token) = endpoint::read(&agent_dir).expect("build published the endpoint");
            let first_url = advertised.url;
            let mut client = Client::connect(&first_url, &token).expect("connects to the agent");
            let now = call(&mut client, "stage.current", json!({}));
            assert_eq!(now["stage"], "menu", "{now}");
            assert_eq!(now["changes"], 0);
            for change in 1..=CHANGES {
                let next = if change % 2 == 1 { "match" } else { "menu" };
                let asked = call(&mut client, "stage.request", json!({ "stage": next }));
                assert_eq!(asked["requested"], next, "{asked}");
                let mut seen = Value::Null;
                for _ in 0..1_000_000 {
                    seen = call(&mut client, "stage.current", json!({}));
                    if seen["changes"] == change {
                        break;
                    }
                    std::thread::yield_now();
                }
                assert_eq!(seen["changes"], change, "change {change} reached: {seen}");
                assert_eq!(seen["stage"], next, "{seen}");
                let checked = call(&mut client, "play.expect", json!({
                    "assertions": [{
                        "name": "the stage predicate sees the rebuilt world",
                        "condition": { "resource": "Stage", "path": "changes", "op": "eq", "value": change }
                    }]
                }));
                assert_eq!(checked["pass"], true, "{checked}");
                // Still the one listener this process opened.
                let (advertised, _) = endpoint::read(&agent_dir).expect("the endpoint stays advertised");
                assert_eq!(advertised.url, first_url, "change {change}: no second listener");
            }
            let refused = client.call("stage.request", json!({ "stage": "" }));
            assert!(refused.is_err(), "an empty name is refused: {refused:?}");
            flag.store(true, Ordering::Relaxed);
        })
        .expect("spawns the client");

    let mut frames = 0;
    while !done.load(Ordering::Relaxed) && frames < FRAME_CAP && !client_thread.is_finished() {
        app.update();
        frames += 1;
        if let Some(next) = take_request(app.world_mut()) {
            let report = change_stage(&mut app, &next, &mut build, StageHooks::default());
            assert!(
                report.carried.iter().any(|n| n.ends_with("::AgentInbox")),
                "the server's inbox is carried: {:?}",
                report.carried
            );
        }
    }
    client_thread
        .join()
        .expect("the client thread finished without a failed assertion");
    assert!(done.load(Ordering::Relaxed), "the conversation did not complete");
    // One audit log for the process (ADR-11635): every stage appends to the same file and the
    // numbering continues, so `seq` runs 1, 2, 3, ... across the changes with no repeat.
    let seqs = audit_seqs(&endpoint::agent_dir(&project));
    assert!(
        seqs.len() as u64 > CHANGES * 3,
        "every call was audited: {seqs:?}"
    );
    let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
    assert_eq!(seqs, expected, "audit seq continues across stage changes");
    let _ = std::fs::remove_dir_all(&project);
}

/// The `seq` of every line of the agent folder's `audit.jsonl`, in file order.
fn audit_seqs(agent_dir: &std::path::Path) -> Vec<u64> {
    let text = std::fs::read_to_string(agent_dir.join("audit.jsonl")).expect("the audit log exists");
    text.lines()
        .map(|line| {
            let entry: Value = serde_json::from_str(line).expect("an audit line is JSON");
            entry["seq"].as_u64().expect("an audit line has a seq")
        })
        .collect()
}

/// A `play.step` still counting frames when the stage changes is answered `stage_changed` on the
/// same connection (ADR-11635), not `F0006` after its timeout, and the connection keeps working.
/// The stage keeps the app's default `TimeUpdateStrategy::Automatic`, so the step's own
/// `ManualDuration` is the sign that it was dispatched; only PreUpdate runs before the change, so
/// no frame of the step is counted.
#[test]
fn a_running_step_is_answered_stage_changed_by_a_stage_change() {
    let project = regia_test_utils::unique_temp_dir("stage_running_step");
    std::fs::create_dir_all(&project).expect("project dir");
    let settings_project = project.clone();
    let mut build = move |_name: &str, app: &mut App| {
        app.add_plugins(MinimalPlugins)
            .insert_resource(regia_agent::AgentSettings {
                project_dir: Some(settings_project.clone()),
            })
            .add_plugins(regia_agent::AgentPlugin);
    };
    let mut app = App::new();
    install(&mut app, "menu", 0);
    build("menu", &mut app);
    app.finish_plugins();
    let manual = |app: &App| {
        matches!(
            app.world().get_resource::<TimeUpdateStrategy>(),
            Some(TimeUpdateStrategy::ManualDuration(_))
        )
    };
    assert!(!manual(&app), "the stage starts on the wall clock");
    let client_project = project.clone();
    let client = std::thread::spawn(move || {
        let mut client =
            Client::connect_project(&client_project).expect("connects to the published endpoint");
        let answer = client.call("play.step", json!({ "frames": 10000, "timeout_ms": 86_400_000 }));
        let error = answer.expect_err("the step cannot finish in the old stage");
        let text = format!("{error:?}");
        assert!(text.contains("stage_changed"), "answered stage_changed: {text}");
        assert!(!text.contains("F0006"), "not a timeout: {text}");
        let stage = call(&mut client, "stage.current", json!({}));
        assert_eq!(
            stage["stage"], "match",
            "the same connection answers after the change: {stage}"
        );
    });
    let mut dispatched = false;
    for _ in 0..FRAME_CAP {
        app.world_mut().run_schedule(PreUpdate);
        dispatched = manual(&app);
        if dispatched || client.is_finished() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(dispatched, "the step was dispatched before replacing the world");
    change_stage(&mut app, "match", &mut build, StageHooks::default());
    for _ in 0..FRAME_CAP {
        app.update();
        if client.is_finished() {
            break;
        }
        std::thread::yield_now();
    }
    client
        .join()
        .expect("the stepping client hears stage_changed and keeps its connection");
    let _ = std::fs::remove_dir_all(project);
}

/// A wait is queued while Time is still at frame zero, before the world is replaced.
/// Running only PreUpdate makes publication of the private wait queue the synchronization
/// point; no Last schedule, sleeps or elapsed-time assertion can finish the wait early.
#[test]
fn a_pending_wait_keeps_its_reply_channel_through_a_stage_change() {
    let project = regia_test_utils::unique_temp_dir("stage_pending_wait");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut build = stage_builder(project.clone());
    let mut app = App::new();
    install(&mut app, "menu", 0);
    build("menu", &mut app);
    app.finish_plugins();
    let client_project = project.clone();
    let client = std::thread::spawn(move || {
        let mut client =
            Client::connect_project(&client_project).expect("connects to the published endpoint");
        let answer = call(
            &mut client,
            "play.wait_until",
            json!({
                "condition": { "resource": "Time", "path": "frame", "op": "gte", "value": 1 }
            }),
        );
        assert_eq!(answer["satisfied"], true, "{answer}");
        let stage = call(&mut client, "stage.current", json!({}));
        assert_eq!(
            stage["stage"], "match",
            "the same connection answers after the wait: {stage}"
        );
    });
    let mut pending = false;
    for _ in 0..FRAME_CAP {
        app.world_mut().run_schedule(PreUpdate);
        pending = app
            .world()
            .iter_resources()
            .any(|(_, info, _)| info.name().ends_with("::WaitQueue"));
        if pending || client.is_finished() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(pending, "the wait was dispatched before replacing the world");
    change_stage(&mut app, "match", &mut build, StageHooks::default());
    for _ in 0..FRAME_CAP {
        app.update();
        if client.is_finished() {
            break;
        }
        std::thread::yield_now();
    }
    client
        .join()
        .expect("the waiting client completes on the same connection");
    let _ = std::fs::remove_dir_all(project);
}
