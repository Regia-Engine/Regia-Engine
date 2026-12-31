// SPDX-License-Identifier: MPL-2.0
//! `agent.steps` over the real WebSocket protocol (ADR-16282, book/agents/steps.md): a mixed list
//! (pause, five frames, an offscreen JPEG screenshot) answers every result in one call; a failing
//! middle step stops the list and names itself; a read-only session refuses a list with an edit
//! before any step runs; a list cannot nest; the in-process transport refuses it.
//!
//! The mixed list renders one offscreen frame (lavapipe in CI); the others need no GPU.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regia::prelude::*;
use regia_agent::client::{Client, ClientError};
use regia_agent::{LocalReply, call_local, endpoint, protocol};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex,
    MeshRenderer, PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// The whole conversation's budget, the app included.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

/// The list's own overall deadline: under a loaded test host the app thread can be starved past
/// the 60 s default while this test still has time.
const LIST_TIMEOUT_MS: u64 = 90_000;

fn project(tag: &str, read_only: bool) -> PathBuf {
    let root = regia_test_utils::unique_drive_project(tag);
    if read_only {
        let state = root.join(regia_core::brand::PROJECT_STATE_DIR);
        std::fs::create_dir_all(&state).expect("state folder");
        std::fs::write(state.join("agent.toml"), "read_only = true\n").expect("agent.toml");
    }
    root
}

fn read_token(agent_dir: &Path) -> String {
    std::fs::read_to_string(agent_dir.join("token"))
        .expect("token file")
        .trim()
        .to_string()
}

fn connect(agent_dir: &Path) -> Client {
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok((advertised, _token)) = endpoint::read(agent_dir)
            && let Ok(connected) = Client::connect(&advertised.url, &read_token(agent_dir))
        {
            return connected;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no endpoint at {}", agent_dir.display());
}

/// Runs `script` against `app` on a client thread while the app updates on this one.
fn converse(mut app: App, project: &Path, script: impl FnOnce(&mut Client) + Send + 'static) {
    let agent_dir = endpoint::agent_dir(project);
    let client = std::thread::Builder::new()
        .name("agent-steps-script".into())
        .spawn(move || script(&mut connect(&agent_dir)))
        .expect("client thread");
    app.finish_plugins();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !client.is_finished() && Instant::now() < deadline {
        app.update();
    }
    assert!(
        client.is_finished(),
        "the script did not finish within {} s",
        SCRIPT_TIMEOUT.as_secs()
    );
    let joined = client.join();
    let _ = std::fs::remove_dir_all(project);
    joined.expect("the scripted conversation finished");
}

/// An app with the agent and no renderer, paused so frames only move on `play.step`.
fn plain_app(project: &Path) -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, regia_agent::AgentPlugin))
        .register_type::<Name>()
        .register_type::<Transform>()
        .insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        })
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app
}

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

fn triangle() -> Arc<CpuMesh> {
    Arc::new(CpuMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-0.95, -0.75, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([0.95, -0.75, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([0.0, 0.95, 0.0], [0.0, 0.0, 1.0], [0.5, 1.0]),
        ],
        indices: vec![0, 1, 2],
    })
}

/// A headless renderer with a camera and a lit triangle, for the offscreen screenshot step.
fn render_app(project: &Path) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.to_path_buf()),
    });
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.depth_prepass = false;
    app.insert_resource(settings);
    app.insert_resource(Environment::new(false, 18_000.0).with_double_sided(true));
    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 2.6));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
            ..Camera::default()
        },
    ));
    let mesh = Transform::default();
    app.world_mut().spawn((
        mesh,
        GlobalTransform(mesh.compute_affine()),
        MeshRenderer::new(
            triangle(),
            Arc::new(CpuMaterial {
                base_color: [0.85, 0.42, 0.12, 1.0],
                roughness: 0.55,
                metallic: 0.0,
                ..CpuMaterial::default()
            }),
        ),
        DirectionalLight {
            direction: [0.15, -0.45, -1.0],
            color: [1.0, 0.96, 0.9],
            illuminance: 90_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
    app
}

fn base64_decode(text: &str) -> Vec<u8> {
    let value = |c: u8| -> u32 {
        match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("not base64: {c}"),
        }
    };
    let bytes: Vec<u8> = text.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= value(*c) << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}

#[test]
fn a_mixed_list_pauses_steps_five_frames_and_screenshots_in_one_call() {
    let project = project("agent-steps-mixed", false);
    let app = render_app(&project);
    converse(app, &project, |client| {
        let before = call(client, "play.pause", json!({}));
        let start = before["frame"].as_u64().expect("frame");
        let list = call(
            client,
            "agent.steps",
            json!({
                "steps": [
                    { "method": "play.pause" },
                    { "method": "play.step", "params": { "frames": 5 } },
                    { "method": "seeing.screenshot", "params": {
                        "target": "offscreen", "width": 128, "height": 96,
                        "format": "jpeg", "max_width": 64 } },
                ],
                "timeout_ms": LIST_TIMEOUT_MS,
            }),
        );
        assert_eq!(list["ok"], true, "{list}");
        assert_eq!(list["completed"], 3, "{list}");
        assert_eq!(list["failed_step"], Value::Null, "{list}");
        assert_eq!(list["permission"], "play", "{list}");
        let results = list["results"].as_array().expect("results");
        assert_eq!(results.len(), 3, "{list}");
        for (index, method) in ["play.pause", "play.step", "seeing.screenshot"]
            .iter()
            .enumerate()
        {
            assert_eq!(results[index]["step"], index, "{list}");
            assert_eq!(results[index]["method"], *method, "{list}");
            assert!(results[index].get("error").is_none(), "{list}");
        }
        // The step waited for its five frames before the screenshot ran.
        let stepped = results[1]["result"]["frame"].as_u64().expect("stepped frame");
        assert!(stepped >= start + 5, "frame {stepped} after {start}: {list}");
        let shot = &results[2]["result"];
        assert_eq!(shot["mime"], "image/jpeg", "{shot}");
        assert_eq!(shot["width"], 64, "{shot}");
        assert_eq!(shot["height"], 48, "{shot}");
        assert_eq!(shot["scaled_from"], json!([128, 96]), "{shot}");
        let jpeg = base64_decode(shot["jpeg_base64"].as_str().expect("jpeg_base64"));
        let decoded = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
    });
}

#[test]
fn a_failing_middle_step_stops_the_list_and_names_itself() {
    let project = project("agent-steps-failing", false);
    let app = plain_app(&project);
    converse(app, &project, |client| {
        let list = call(
            client,
            "agent.steps",
            json!({
                "steps": [
                    { "method": "play.pause" },
                    { "method": "seeing.screenshot", "params": { "format": "webp" } },
                    { "method": "scene.spawn", "params": { "name": "steps-after-failure" } },
                ],
            }),
        );
        assert_eq!(list["ok"], false, "{list}");
        assert_eq!(list["completed"], 1, "{list}");
        assert_eq!(list["failed_step"], 1, "{list}");
        let results = list["results"].as_array().expect("results");
        assert_eq!(
            results.len(),
            2,
            "the step after the failure must not run: {list}"
        );
        assert_eq!(results[0]["result"]["paused"], true, "{list}");
        let failed = &results[1];
        assert_eq!(failed["method"], "seeing.screenshot", "{list}");
        assert!(failed.get("result").is_none(), "{list}");
        assert_eq!(failed["error"]["code"], protocol::INVALID_PARAMS, "{list}");
        assert_eq!(failed["error"]["data"]["code"], "F0002", "{list}");
        // The third step never ran: its entity is not there, while the same call made alone is.
        call(client, "scene.spawn", json!({ "name": "steps-control" }));
        let after = call(client, "scene.query_entities", json!({ "name": "steps-*" }));
        let names: Vec<&str> = after["entities"]
            .as_array()
            .expect("entities")
            .iter()
            .filter_map(|row| row["name"].as_str())
            .collect();
        assert_eq!(names, ["steps-control"], "{after}");
    });
}

#[test]
fn a_read_only_session_refuses_a_list_with_an_edit_before_any_step_runs() {
    let project = project("agent-steps-read-only", true);
    let app = plain_app(&project);
    converse(app, &project, |client| {
        let refused = client.call(
            "agent.steps",
            json!({
                "steps": [
                    { "method": "agent.hello" },
                    { "method": "scene.spawn", "params": { "name": "steps-probe" } },
                ],
            }),
        );
        let Err(ClientError::Rpc(error)) = refused else {
            panic!("a read-only session ran a list with an edit: {refused:?}");
        };
        assert_eq!(error.code, protocol::PERMISSION_DENIED, "{error:?}");
        let data = error.data.as_ref().expect("data");
        assert_eq!(data["code"], "F0012", "{error:?}");
        assert_eq!(data["step"], 1, "{error:?}");
        assert!(error.message.contains("edit_scene"), "{error:?}");
        assert!(
            data["hint"].as_str().unwrap_or("").contains("read_only"),
            "{error:?}"
        );
        // Nothing was spawned, and a read-only list still runs.
        let probes = call(client, "scene.query_entities", json!({ "name": "steps-probe" }));
        assert_eq!(probes["count"], 0, "{probes}");
        let reads = call(
            client,
            "agent.steps",
            json!({ "steps": [{ "method": "agent.hello" }, { "method": "agent.guide", "params": { "topic": "steps" } }] }),
        );
        assert_eq!(reads["ok"], true, "{reads}");
        assert_eq!(reads["permission"], "read", "{reads}");
        assert!(
            reads["results"][1]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("agent.steps"),
            "{reads}"
        );
    });
}

#[test]
fn lists_do_not_nest_and_unknown_methods_are_refused_up_front() {
    let project = project("agent-steps-nesting", false);
    let app = plain_app(&project);
    converse(app, &project, |client| {
        let nested = client.call(
            "agent.steps",
            json!({ "steps": [
                { "method": "play.pause" },
                { "method": "agent.steps", "params": { "steps": [{ "method": "agent.hello" }] } },
            ] }),
        );
        let Err(ClientError::Rpc(error)) = nested else {
            panic!("a nested list ran: {nested:?}");
        };
        assert_eq!(error.code, protocol::INVALID_PARAMS, "{error:?}");
        assert!(error.message.contains("step 1"), "{error:?}");
        let unknown = client.call(
            "agent.steps",
            json!({ "steps": [{ "method": "play.pause" }, { "method": "no.such_method" }] }),
        );
        let Err(ClientError::Rpc(error)) = unknown else {
            panic!("a list with an unknown method ran: {unknown:?}");
        };
        assert_eq!(error.code, protocol::NOT_FOUND, "{error:?}");
        assert_eq!(error.data.as_ref().map(|d| d["step"].clone()), Some(json!(1)));
        // The connection is still usable after the refusals.
        assert_eq!(
            call(
                client,
                "agent.steps",
                json!({ "steps": [{ "method": "agent.hello" }] })
            )["ok"],
            true
        );
    });
}

#[test]
fn the_in_process_transport_refuses_a_list() {
    let mut world = World::new();
    match call_local(
        &mut world,
        "agent.steps",
        json!({ "steps": [{ "method": "agent.hello" }] }),
        Some("steps-test"),
    ) {
        LocalReply::Done(result) => {
            let error = result.expect_err("in-process lists are refused");
            assert_eq!(error.code, protocol::UNSUPPORTED, "{error:?}");
        }
        LocalReply::Pending(_) => panic!("agent.steps answered later on the in-process transport"),
    }
}
