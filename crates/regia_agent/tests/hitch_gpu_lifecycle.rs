// SPDX-License-Identifier: MPL-2.0
//! An active hitch capture keeps what it turned on, and a capture that replaces an abandoned one
//! hands that state on. The renderer replacement models a game-frame warm returning a renderer
//! without the stand-in's timer. An abandoned report goes through a real connection: only the
//! connection's deadline (F0006 to the caller) marks a request as given up, and that mark is what
//! lets the next request replace the report instead of being refused.
//!
//! `cargo test -p regia_agent --test hitch_gpu_lifecycle`

use std::path::Path;
use std::sync::mpsc;
use std::thread::JoinHandle;

use regia_agent::client::{Client, ClientError};
use regia_agent::{AgentPlugin, AgentSettings, HitchDrive, LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{FrameRenderer, RenderDevice, RuntimeRenderer};
use serde_json::{Value, json};

/// App frames one step of a conversation may take at most. A report of `seconds` ends after a
/// known number of them (the app steps a fixed 1/60 s); the cap only bounds a hang.
const FRAME_CAP: u32 = 1 << 20;

/// The client thread: the retry's reply, or what went wrong before it.
type Conversation = JoinHandle<Result<Value, String>>;

fn set_timing(app: &mut App, enabled: bool) {
    app.world_mut()
        .resource_scope(|world, mut renderer: Mut<RuntimeRenderer>| {
            renderer
                .0
                .set_gpu_timing(world.resource::<RenderDevice>(), enabled);
        });
}

fn gpu_timing(app: &App) -> bool {
    app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled()
}

fn drive(app: &App) -> Option<String> {
    app.world()
        .get_resource::<HitchDrive>()
        .map(|drive| drive.name.clone())
}

/// The app a capture runs in: the agent plugin (its listener publishes the endpoint a client
/// connects to) stepping a fixed 1/60 s per update.
fn agent_app(project: &Path, device: RenderDevice) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentSettings {
            project_dir: Some(project.to_path_buf()),
        })
        .insert_resource(device)
        .insert_resource(RuntimeRenderer::default())
        .add_plugins(AgentPlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.finish_plugins();
    app.update();
    app
}

/// A client of the app in `project`. It asks for the report in `orphan` and waits until its
/// caller hears F0006 for it, signals that on `given_up`, then asks for the report in `retry`
/// and finishes with that reply.
fn client_thread(project: &Path, orphan: Value, retry: Value, given_up: mpsc::Sender<()>) -> Conversation {
    let project = project.to_path_buf();
    std::thread::Builder::new()
        .name("hitch-orphan-client".into())
        .spawn(move || {
            let mut client = Client::connect_project(&project).map_err(|err| format!("connect: {err:?}"))?;
            match client.call("play.hitch_report", orphan) {
                Err(ClientError::Rpc(err))
                    if err.data.as_ref().and_then(|d| d["code"].as_str()) == Some("F0006") => {}
                other => {
                    let heard = match other {
                        Ok(value) => format!("a reply: {value}"),
                        Err(err) => format!("{err:?}"),
                    };
                    return Err(format!("the first report's caller did not hear F0006: {heard}"));
                }
            }
            // The connection marks the request as given up before its caller hears F0006.
            let _ = given_up.send(());
            client
                .call("play.hitch_report", retry)
                .map_err(|err| format!("the retry: {err:?}"))
        })
        .expect("spawns the client")
}

/// Runs app frames until `done` holds, then hands the client back. A client that ended first
/// fails the step with what it got: nothing it waits for can make `done` true any more.
fn pump_until(app: &mut App, client: Conversation, done: impl Fn(&App) -> bool) -> Conversation {
    for _ in 0..FRAME_CAP {
        if done(app) {
            return client;
        }
        if client.is_finished() {
            break;
        }
        app.update();
    }
    panic!(
        "the step was not reached within {FRAME_CAP} app frames or the client ended first: {:?}",
        client.join()
    );
}

/// Waits until the client heard F0006 for the first report, then hands it back.
fn heard_f0006(heard: mpsc::Receiver<()>, client: Conversation) -> Conversation {
    if heard.recv().is_err() {
        panic!("the client ended before it heard F0006: {:?}", client.join());
    }
    client
}

/// Runs app frames until the client finished (a reply needs app frames) and returns the retry's
/// reply.
fn finish(app: &mut App, client: Conversation) -> Value {
    for _ in 0..FRAME_CAP {
        if client.is_finished() {
            break;
        }
        app.update();
    }
    assert!(
        client.is_finished(),
        "the conversation did not end within {FRAME_CAP} app frames"
    );
    match client.join() {
        Ok(Ok(reply)) => reply,
        Ok(Err(err)) => panic!("the retry failed: {err}"),
        Err(_) => panic!("the client thread panicked"),
    }
}

#[test]
fn a_capture_reasserts_gpu_timing_after_replacement_and_restores_the_original_setting() {
    for initially_on in [false, true] {
        let project = regia_test_utils::TempDir::new("hitch-gpu-lifecycle");
        let device = RenderDevice::shared_headless().expect("headless timestamp adapter");
        // Apple GPUs run no frame timer (ADR-10943): `set_gpu_timing(true)` leaves timing off
        // there. Every other backend must time, so the lifecycle below is checked in full.
        let timed = device.capabilities.timestamp_mode.is_timed();
        if !timed {
            assert_eq!(
                device.capabilities.backend,
                wgpu::Backend::Metal,
                "timestamp coverage requires a capable adapter"
            );
            eprintln!(
                "SKIPPED, NOT CHECKED: {} ({:?}) runs no frame timer (ADR-10943); the request \
                 lifecycle is not checked here, only that the capture finishes and leaves timing \
                 off. Run this test on a timestamp adapter (lavapipe, a desktop card).",
                device.capabilities.adapter_name, device.capabilities.backend
            );
        }
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AgentSettings {
                project_dir: Some(project.path().to_path_buf()),
            })
            .insert_resource(device)
            .insert_resource(RuntimeRenderer::default())
            .add_plugins(AgentPlugin);
        regia_app::enable_fixed_step(&mut app, 60.0);
        app.finish_plugins();
        app.update();
        set_timing(&mut app, initially_on);
        let LocalReply::Pending(reply) = call_local(
            app.world_mut(),
            "play.hitch_report",
            json!({ "seconds": 0.25, "warmup_s": 0.0 }),
            Some("gpu-lifecycle-test"),
        ) else {
            panic!("capture did not start");
        };
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            timed
        );

        app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        assert!(!app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled());
        app.update();
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            timed,
            "the active capture lost its request after renderer replacement"
        );
        let mut finished = false;
        for _ in 0..32 {
            app.update();
            if let Ok(response) = reply.try_recv() {
                assert!(response.error.is_none(), "{:?}", response.error);
                finished = true;
                break;
            }
        }
        assert!(finished, "capture did not finish within fixed steps");
        assert_eq!(
            app.world().resource::<RuntimeRenderer>().0.gpu_timing_enabled(),
            initially_on && timed
        );
    }
}

/// A report that found the GPU timer off turned it on. Its retry finds the timer already on, and
/// still turns it off when it ends: the timer was off before the report the retry replaced, and
/// that is the state the retry restores.
#[test]
fn a_retry_that_replaces_an_abandoned_report_turns_the_timer_off_again() {
    let project = regia_test_utils::TempDir::new("hitch-gpu-lifecycle");
    let device = RenderDevice::shared_headless().expect("headless timestamp adapter");
    // Apple GPUs run no frame timer (ADR-10943), so there is no timer state to hand on.
    if !device.capabilities.timestamp_mode.is_timed() {
        assert_eq!(
            device.capabilities.backend,
            wgpu::Backend::Metal,
            "timestamp coverage requires a capable adapter"
        );
        eprintln!(
            "SKIPPED, NOT CHECKED: {} ({:?}) runs no frame timer (ADR-10943); run this test on a \
             timestamp adapter (lavapipe, a desktop card).",
            device.capabilities.adapter_name, device.capabilities.backend
        );
        return;
    }
    let mut app = agent_app(project.path(), device);
    assert!(
        !gpu_timing(&app),
        "a fresh renderer does not time: the first report finds the timer off"
    );
    let (given_up, heard) = mpsc::channel();
    let client = client_thread(
        project.path(),
        // `timeout_ms: 0` is the connection's shortest deadline. The app runs this report for
        // 600 s of its clock, so nothing answers the request in time.
        json!({ "seconds": 600.0, "warmup_s": 0.0, "timeout_ms": 0 }),
        json!({ "seconds": 0.25, "warmup_s": 0.0 }),
        given_up,
    );
    let client = pump_until(&mut app, client, gpu_timing);
    let client = heard_f0006(heard, client);
    assert!(
        gpu_timing(&app),
        "the abandoned report still runs, with the timer it turned on"
    );
    let reply = finish(&mut app, client);
    assert!(
        reply["frames"].as_u64().is_some_and(|frames| frames > 0),
        "{reply}"
    );
    assert!(
        !gpu_timing(&app),
        "the timer was off before the abandoned report, so it is off again after the retry"
    );
}

/// A report with a drive replaced by a retry that has a drive too leaves exactly the retry's
/// drive: the replaced report's drive is gone once the retry runs, and the retry's ends with it.
#[test]
fn a_retry_with_a_drive_leaves_exactly_its_own_drive() {
    let project = regia_test_utils::TempDir::new("hitch-gpu-lifecycle");
    let device = RenderDevice::shared_headless().expect("headless timestamp adapter");
    let mut app = agent_app(project.path(), device);
    let (given_up, heard) = mpsc::channel();
    let client = client_thread(
        project.path(),
        json!({ "seconds": 600.0, "warmup_s": 0.0, "timeout_ms": 0, "drive": "orphan" }),
        json!({ "seconds": 0.25, "warmup_s": 0.0, "drive": "retry" }),
        given_up,
    );
    let client = pump_until(&mut app, client, |app| drive(app).as_deref() == Some("orphan"));
    let client = heard_f0006(heard, client);
    assert_eq!(
        drive(&app).as_deref(),
        Some("orphan"),
        "the abandoned report still runs its drive"
    );
    let client = pump_until(&mut app, client, |app| drive(app).as_deref() == Some("retry"));
    let reply = finish(&mut app, client);
    assert_eq!(reply["drive"], "retry", "{reply}");
    assert_eq!(drive(&app), None, "the retry's drive ends with the retry");
}
