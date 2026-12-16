// SPDX-License-Identifier: MPL-2.0
//! End-to-end smoke for the feel surface (ADR-14792): a client drives a headless app over the
//! real protocol. `feel.compare` passes a built-in scenario against itself, fails a run with 10 %
//! more thrust and names `time_to_cruise`, and answers the same JSON twice; `feel.record` starts
//! the app's recorder, the app steps, and `feel.record { stop }` writes a recording whose row times
//! are the fixed tick times. No window, no GPU.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia::prelude::*;
use regia_agent::client::{Client, ClientError};
use regia_agent::endpoint;
use regia_feel::{Recording, Unit};
use regia_physics::feel::{
    FeelPlugin, FeelRecorder, default_hover_params, feel_record_system, run_scenario_with,
};
use regia_physics::vehicle::VehicleConfig;
use serde_json::{Value, json};

/// Wall-clock guard: the whole conversation must finish well inside this.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

/// The tolerance the compare calls use: the hover-accel metrics a driver notices.
const TOLERANCE: &str = r#"(
    format_version: 1,
    alignment: SameTicks,
    channels: { "speed": (abs: 0.001, rel: 0.001, rms: None) },
    metrics: [
        (name: "time_to_cruise", kind: TimeToThreshold(threshold: 27.0, rising: true), channel: "fwd", abs: 0.02, rel: 0.0),
        (name: "top_speed", kind: Peak, channel: "speed", abs: 0.001, rel: 0.001),
    ],
)
"#;

/// Fixed ticks counted by [`count_ticks`]; the recorded channel.
#[derive(Resource, Default)]
struct Ticks(u32);

/// Counts one fixed tick.
fn count_ticks(mut ticks: ResMut<Ticks>) {
    ticks.0 += 1;
}

/// The recorded channel: the tick count.
fn read_ticks(world: &World) -> f64 {
    world.get_resource::<Ticks>().map_or(0.0, |t| f64::from(t.0))
}

/// Calls one protocol method, unwrapping errors with the method name in the message.
fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

/// Calls a method that must fail and returns its `data.code`.
fn call_err(client: &mut Client, method: &str, params: Value) -> String {
    match client.call(method, params) {
        Ok(value) => panic!("{method} answered {value}, expected an error"),
        Err(ClientError::Rpc(err)) => err
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Err(err) => panic!("{method} transport failure: {err:?}"),
    }
}

/// Writes the built-in hover-accel run (thrust scaled by `thrust`) to `path`.
fn write_hover_accel(path: &Path, thrust: f32) {
    let mut hull = default_hover_params();
    hull.thrust_accel *= thrust;
    let recording = run_scenario_with("hover-accel", "smoke", &hull, &VehicleConfig::default())
        .expect("hover-accel runs");
    std::fs::write(path, recording.to_text().expect("recording text")).expect("write recording");
}

#[test]
fn feel_agent_smoke() {
    let project = std::env::temp_dir().join(format!("regia-agent-feel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&project);
    let feel_dir = project.join("feel");
    std::fs::create_dir_all(&feel_dir).expect("project dir");
    write_hover_accel(&feel_dir.join("base.feelrec"), 1.0);
    write_hover_accel(&feel_dir.join("thrust.feelrec"), 1.1);
    std::fs::write(feel_dir.join("hover-accel.feeltol.ron"), TOLERANCE).expect("write tolerance");

    let mut recorder = FeelRecorder::new("smoke-game", "smoke");
    recorder
        .register("ticks", Unit::One, read_ticks)
        .expect("register ticks");

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(recorder)
        .insert_resource(Ticks::default())
        .add_plugins(FeelPlugin)
        .add_systems(FixedUpdate, count_ticks.before(feel_record_system))
        .insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.clone()),
        })
        .add_plugins(regia_agent::AgentPlugin)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));

    let script_ok = Arc::new(AtomicBool::new(false));
    let flag = script_ok.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let project_for_script = project.clone();

    let script = std::thread::Builder::new()
        .name("agent-feel-smoke".into())
        .spawn(move || {
            let mut client = None;
            for _ in 0..2000 {
                if let Ok((advertised, _token)) = endpoint::read(&agent_dir)
                    && let Ok(connected) = Client::connect(&advertised.url, &read_token(&agent_dir))
                {
                    client = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let Some(mut client) = client else {
                panic!("no endpoint at {}", agent_dir.display());
            };

            // Discovery: the schema lists both methods and the guide topic names them.
            let schema = call(&mut client, "agent.schema", json!({}));
            let names: Vec<&str> = schema["methods"]
                .as_array()
                .expect("methods")
                .iter()
                .map(|m| m["name"].as_str().expect("name"))
                .collect();
            assert!(names.contains(&"feel.compare"), "{names:?}");
            assert!(names.contains(&"feel.record"), "{names:?}");
            let guide = call(&mut client, "agent.guide", json!({ "topic": "feel" }));
            assert!(guide["text"].as_str().unwrap_or("").contains("feel.compare"), "{guide}");

            // Same run twice: pass, every metric present.
            let same = json!({
                "before": "feel/base.feelrec",
                "after": "feel/base.feelrec",
                "tolerance": "feel/hover-accel.feeltol.ron",
            });
            let report = call(&mut client, "feel.compare", same.clone());
            assert_eq!(report["pass"], true, "{report}");
            assert_eq!(report["metrics"].as_array().map(Vec::len), Some(2), "{report}");
            let again = call(&mut client, "feel.compare", same);
            assert_eq!(report.to_string(), again.to_string(), "the report is the same both times");

            // 10 % more thrust reaches cruise sooner: fails and names time_to_cruise.
            let report = call(
                &mut client,
                "feel.compare",
                json!({
                    "before": "feel/base.feelrec",
                    "after": "feel/thrust.feelrec",
                    "tolerance": "feel/hover-accel.feeltol.ron",
                }),
            );
            assert_eq!(report["pass"], false, "{report}");
            let failing: Vec<&str> = report["metrics"]
                .as_array()
                .expect("metrics")
                .iter()
                .filter(|m| m["pass"] == false)
                .filter_map(|m| m["name"].as_str())
                .collect();
            assert!(failing.contains(&"time_to_cruise"), "{report}");

            // Errors keep their codes.
            let missing = call_err(
                &mut client,
                "feel.compare",
                json!({ "before": "feel/base.feelrec", "after": "feel/none.feelrec", "tolerance": "feel/hover-accel.feeltol.ron" }),
            );
            assert_eq!(missing, "F0003");
            let bad_tol = call_err(
                &mut client,
                "feel.compare",
                json!({ "before": "feel/base.feelrec", "after": "feel/base.feelrec", "tolerance": "feel/base.feelrec" }),
            );
            assert_eq!(bad_tol, "feel_tolerance_invalid");
            let not_recording = call_err(&mut client, "feel.record", json!({ "stop": { "out": "feel/rec.feelrec" } }));
            assert_eq!(not_recording, "feel_record_invalid");
            let unknown = call_err(
                &mut client,
                "feel.record",
                json!({ "start": { "scenario": "smoke", "channels": ["nope"] } }),
            );
            assert_eq!(unknown, "feel_record_invalid");

            // Record: start, step ten frames, stop.
            let _ = call(&mut client, "play.pause", json!({}));
            let started = call(
                &mut client,
                "feel.record",
                json!({ "start": { "scenario": "smoke-run", "channels": ["ticks"] } }),
            );
            assert_eq!(started["recording"], true, "{started}");
            assert_eq!(started["channels"], json!(["ticks"]), "{started}");
            let twice = call_err(&mut client, "feel.record", json!({ "start": { "scenario": "again" } }));
            assert_eq!(twice, "feel_record_invalid");
            let _ = call(&mut client, "play.step", json!({ "frames": 10 }));
            let stopped = call(&mut client, "feel.record", json!({ "stop": { "out": "feel/rec.feelrec" } }));
            assert_eq!(stopped["scenario"], "smoke-run", "{stopped}");
            let rows = stopped["rows"].as_u64().expect("rows");
            assert!(rows >= 5, "{stopped}");

            let text = std::fs::read_to_string(project_for_script.join("feel/rec.feelrec")).expect("recording written");
            let recording = Recording::parse(&text).expect("recording parses");
            assert_eq!(recording.meta_value("game"), Some("smoke-game"));
            assert_eq!(recording.meta_value("tick_hz"), Some("60"));
            // Row k is fixed tick k after the start: t = k / 60, and the tick channel climbs by one.
            for (k, row) in recording.rows.iter().enumerate() {
                let expected = (k as f64 + 1.0) * (1.0 / 60.0);
                assert_eq!(row.t, expected, "row {k}");
            }
            let ticks: Vec<f64> = recording.rows.iter().map(|r| r.values[0]).collect();
            assert!(ticks.windows(2).all(|w| w[1] == w[0] + 1.0), "{ticks:?}");

            flag.store(true, Ordering::Relaxed);
        })
        .expect("client thread");

    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    app.finish_plugins();
    while !script_ok.load(Ordering::Relaxed) && Instant::now() < deadline {
        app.update();
    }
    script.join().expect("script finished");
    assert!(
        script_ok.load(Ordering::Relaxed),
        "the scripted conversation did not complete within {} s",
        SCRIPT_TIMEOUT.as_secs()
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// Reads the bearer token the app wrote.
fn read_token(agent_dir: &Path) -> String {
    std::fs::read_to_string(agent_dir.join("token")).expect("token file")
}
