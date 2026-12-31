// SPDX-License-Identifier: MPL-2.0
//! `play.replay_budget` on a small recorded world without a renderer. Limits are either far above
//! any frame time or below the report's resolution, so no test depends on how fast it runs.
#![cfg(test)]

use std::path::{Path, PathBuf};

use crossbeam_channel::Receiver;
use regia_app::enable_fixed_step;
use regia_framework::demo::DemoHeader;
use regia_framework::demo_world::{DemoTracked, DemoWorldPlugin};
use regia_framework::input_recording::InputRecordingSet;
use regia_input::{ActionKind, InputConfig, InputPlugin};
use regia_scene::components::Name;

use super::*;

/// Steps of the recorded session.
const STEPS: u32 = 24;

/// A tracked counter: one per fixed step.
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
struct Walker {
    steps: u32,
}

fn walk(mut walkers: Query<&mut Walker>) {
    for mut walker in &mut walkers {
        walker.steps += 1;
    }
}

/// A folder of its own per test, removed at the end.
struct Project(PathBuf);

impl Project {
    fn new(tag: &str) -> Self {
        Self(regia_test_utils::unique_temp_dir(tag))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app(project: &Project) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins((
        InputPlugin::new(InputConfig::new().action("Move", ActionKind::Axis1D)),
        DemoWorldPlugin,
    ));
    app.register_type::<Walker>().register_type::<Name>();
    app.insert_resource(crate::AgentSettings {
        project_dir: Some(project.path().to_path_buf()),
    });
    app.init_resource::<ReplayBudgetSessions>()
        .add_systems(First, advance_replay_budget)
        .add_systems(FixedUpdate, walk.after(InputRecordingSet));
    enable_fixed_step(&mut app, 60.0);
    app.world_mut()
        .spawn((DemoTracked, Name::new("walker"), Walker::default()));
    app.update();
    app
}

/// Records [`STEPS`] steps of the test world.
fn record() -> DemoRecording {
    let project = Project::new("replay-budget-record");
    let mut app = app(&project);
    let request = |app: &mut App, request| {
        app.world_mut().resource_mut::<DemoDriver>().request(request);
    };
    request(
        &mut app,
        DemoRequest::Record {
            header: DemoHeader::new("yard", 7, 60, 6),
            actions: Some(vec!["Move".to_owned()]),
        },
    );
    app.update();
    for step in 1..=STEPS {
        if step == STEPS {
            request(&mut app, DemoRequest::StopRecording { path: None });
        }
        app.update();
    }
    app.world()
        .resource::<DemoDriver>()
        .recording()
        .cloned()
        .expect("recorded")
}

fn save(project: &Project, demo: &DemoRecording) {
    demo.save(&project.path().join("run.regiademo")).expect("saved");
}

fn ask(app: &mut App, params: Value) -> Result<Receiver<Response>, RpcError> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    start(app.world_mut(), &params, json!(1), tx).map(|()| rx)
}

/// Runs the app until the reply is in: the result, or the error object.
fn run(app: &mut App, params: Value) -> Result<Value, Value> {
    let rx = ask(app, params).map_err(|e| serde_json::to_value(e).expect("json"))?;
    for _ in 0..STALL_FRAMES * 2 {
        app.update();
        if let Ok(response) = rx.try_recv() {
            let mut body = serde_json::to_value(response).expect("json");
            return if body["error"].is_null() {
                Ok(body["result"].take())
            } else {
                Err(body["error"].take())
            };
        }
    }
    panic!("no reply");
}

#[test]
fn a_replay_under_budget_reports_every_measured_frame() {
    let project = Project::new("replay-budget-pass");
    save(&project, &record());
    let mut app = app(&project);
    let report = run(
        &mut app,
        json!({ "replay": "run.regiademo", "budget": { "p95_ms": 1e9, "max_ms": 1e9, "warmup_frames": 4 } }),
    )
    .expect("under budget");
    assert_eq!(report["passed"], true);
    assert_eq!(report["replayed_frames"], STEPS);
    assert_eq!(report["work"]["frames"], STEPS - 4);
    assert_eq!(report["run"]["hashes_checked"], true);
    assert_eq!(report["run"]["tick_rate_hz"], 60.0);
    assert!(report["gpu"].is_null(), "no renderer, no GPU times");
    let worst = report["worst"].as_array().expect("worst");
    assert_eq!(worst.len(), perf_budget::WORST_FRAMES);
    for pair in worst.windows(2) {
        assert!(pair[0]["work_ms"].as_f64() >= pair[1]["work_ms"].as_f64());
    }
    for frame in worst {
        let index = frame["frame"].as_u64().expect("index");
        assert!((4..u64::from(STEPS)).contains(&index), "frame {index}");
    }
}

#[test]
fn a_replay_over_budget_answers_with_the_numbers() {
    let project = Project::new("replay-budget-over");
    save(&project, &record());
    let mut app = app(&project);
    let error = run(
        &mut app,
        json!({ "replay": "run.regiademo", "budget": { "max_ms": 1e-9, "warmup_frames": 0 } }),
    )
    .expect_err("over budget");
    assert_eq!(error["data"]["code"], "budget_exceeded");
    let report = &error["data"]["report"];
    assert_eq!(report["passed"], false);
    assert_eq!(report["exceeded"][0]["limit"], "max_ms");
    assert_eq!(report["exceeded"][0]["measured_ms"], report["work"]["max_ms"]);
}

#[test]
fn a_desync_fails_whatever_the_budget_says() {
    let project = Project::new("replay-budget-desync");
    let mut demo = record();
    demo.keyframes[2].state_hash ^= 1;
    save(&project, &demo);
    let mut app = app(&project);
    let error = run(
        &mut app,
        json!({ "replay": "run.regiademo", "budget": { "max_ms": 1e9, "warmup_frames": 0 } }),
    )
    .expect_err("desync");
    assert_eq!(error["data"]["code"], "replay_desync");
    assert_eq!(error["data"]["tick"], 12);
}

#[test]
fn inputs_alone_play_without_hash_checks() {
    let project = Project::new("replay-budget-inputs");
    let mut demo = record();
    demo.keyframes.clear();
    save(&project, &demo);
    let mut app = app(&project);
    let report = run(
        &mut app,
        json!({ "replay": "run.regiademo", "budget": { "max_ms": 1e9, "warmup_frames": 0 } }),
    )
    .expect("plays");
    assert_eq!(report["replayed_frames"], STEPS);
    assert_eq!(report["run"]["hashes_checked"], false);
}

#[test]
fn the_project_table_is_the_default_budget() {
    let project = Project::new("replay-budget-table");
    save(&project, &record());
    std::fs::write(
        project.path().join("Regia.toml"),
        "[perf_budget]\nreplay = \"run.regiademo\"\np99_ms = 1e9\nwarmup_frames = 3\n",
    )
    .expect("manifest");
    let mut app = app(&project);
    let report = run(&mut app, json!({})).expect("under budget");
    assert_eq!(report["budget"]["p99_ms"], 1e9);
    assert_eq!(report["work"]["frames"], STEPS - 3);
}

#[test]
fn a_run_without_a_budget_only_measures() {
    let project = Project::new("replay-budget-none");
    let mut demo = record();
    // The default warmup is longer than the short recording.
    let row = demo.steps[0].clone();
    demo.keyframes.clear();
    demo.steps.resize(200, row);
    demo.timestamps.clear();
    demo.header.step_count = 200;
    save(&project, &demo);
    let mut app = app(&project);
    let report = run(&mut app, json!({ "replay": "run.regiademo" })).expect("measures");
    assert_eq!(report["passed"], true);
    assert_eq!(report["budget"]["max_ms"], Value::Null);
}

#[test]
fn refused_requests_name_their_reason_and_change_nothing() {
    let project = Project::new("replay-budget-refused");
    let mut demo = record();
    save(&project, &demo);
    demo.header.tick_rate_hz = 30;
    demo.save(&project.path().join("slow.regiademo")).expect("saved");
    std::fs::write(project.path().join("junk.regiademo"), "junk").expect("written");
    let mut app = app(&project);
    let before = *app.world().resource::<TimeUpdateStrategy>();
    let limits = json!({ "max_ms": 1e9, "warmup_frames": 0 });
    for (params, code) in [
        (json!({}), "F0002"),
        (json!({ "replay": 3 }), "F0002"),
        (
            json!({ "replay": "none.regiademo", "budget": limits }),
            "replay_not_found",
        ),
        (
            json!({ "replay": "junk.regiademo", "budget": limits }),
            "replay_unplayable",
        ),
        (
            json!({ "replay": "slow.regiademo", "budget": limits }),
            "replay_unplayable",
        ),
        (
            json!({ "replay": "run.regiademo", "budget": { "max_ms": 1.0, "warmup_frames": STEPS } }),
            "replay_unplayable",
        ),
        (
            json!({ "replay": "run.regiademo", "budget": {} }),
            "budget_invalid",
        ),
        (
            json!({ "replay": "run.regiademo", "budget": { "p90_ms": 1.0 } }),
            "budget_invalid",
        ),
    ] {
        let error = ask(&mut app, params.clone()).expect_err("refused");
        let data = error.data.expect("data");
        assert_eq!(data["code"], code, "{params}");
    }
    assert_eq!(*app.world().resource::<TimeUpdateStrategy>(), before);
    assert!(app.world().resource::<ReplayBudgetSessions>().running.is_none());
}

#[test]
fn one_replay_at_a_time_and_the_clock_comes_back() {
    let project = Project::new("replay-budget-busy");
    save(&project, &record());
    let mut app = app(&project);
    app.insert_resource(TimeUpdateStrategy::Automatic);
    let params = json!({ "replay": "run.regiademo", "budget": { "max_ms": 1e9, "warmup_frames": 0 } });
    let rx = ask(&mut app, params.clone()).expect("starts");
    assert!(matches!(
        app.world().resource::<TimeUpdateStrategy>(),
        TimeUpdateStrategy::ManualDuration(_)
    ));
    let error = ask(&mut app, params).expect_err("busy");
    assert_eq!(error.data.expect("data")["code"], "F0017");
    for _ in 0..STEPS * 2 {
        app.update();
    }
    assert!(rx.try_recv().is_ok());
    assert_eq!(
        *app.world().resource::<TimeUpdateStrategy>(),
        TimeUpdateStrategy::Automatic
    );
    assert_eq!(app.world().resource::<DemoDriver>().mode(), DemoMode::Idle);
}

#[test]
fn a_paused_replay_is_given_up() {
    let project = Project::new("replay-budget-stalled");
    save(&project, &record());
    let mut app = app(&project);
    let rx = ask(
        &mut app,
        json!({ "replay": "run.regiademo", "budget": { "max_ms": 1e9, "warmup_frames": 0 } }),
    )
    .expect("starts");
    for _ in 0..10 {
        app.update();
    }
    app.world_mut()
        .resource_mut::<DemoDriver>()
        .request(DemoRequest::Pause(true));
    for _ in 0..STALL_FRAMES + 2 {
        app.update();
    }
    let body = serde_json::to_value(rx.try_recv().expect("answers")).expect("json");
    assert_eq!(body["error"]["data"]["code"], "replay_stalled");
}

/// `play.replay_budget` through `process_requests`: the envelope, permission and contract gates let
/// it in, the answer waits for the replay's end, and an unknown replay is refused at once.
#[test]
fn the_dispatcher_answers_when_the_replay_has_ended() {
    use crate::dispatch::{AgentInbox, RateLimit, process_requests};
    use crate::protocol::Request;
    use crate::safety::AgentSession;
    use crate::server::Inbound;

    let project = Project::new("replay-budget-dispatch");
    save(&project, &record());
    let mut app = app(&project);
    app.init_resource::<AgentSession>().init_resource::<RateLimit>();
    let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
    app.world_mut().insert_resource(AgentInbox(inbox_rx));
    let ask = |app: &mut App, id: u32, replay: &str| {
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(id)),
            method: "play.replay_budget".into(),
            params: json!({ "replay": replay, "budget": { "max_ms": 1e9, "warmup_frames": 4 } }),
        };
        inbox_tx.send(Inbound { request, reply }).expect("queued");
        process_requests(app.world_mut());
        answer
    };

    let missing = ask(&mut app, 1, "none.regiademo");
    let body = serde_json::to_value(missing.try_recv().expect("refused at once")).expect("json");
    assert_eq!(body["error"]["data"]["code"], "replay_not_found", "{body}");

    let answer = ask(&mut app, 2, "run.regiademo");
    assert!(answer.try_recv().is_err(), "the answer waits for the replay");
    let mut body = Value::Null;
    for _ in 0..STALL_FRAMES * 2 {
        app.update();
        if let Ok(response) = answer.try_recv() {
            body = serde_json::to_value(response).expect("json");
            break;
        }
    }
    assert_eq!(body["id"], 2, "{body}");
    assert_eq!(body["result"]["passed"], true, "{body}");
    assert_eq!(body["result"]["replayed_frames"], STEPS, "{body}");
}
