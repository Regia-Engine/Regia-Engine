// SPDX-License-Identifier: MPL-2.0
//! Multirotor audio end-to-end through the agent dispatcher (ADR-15930, `book/agents/rotor-audio.md`):
//! `audio.rotor_audio_set` attaches and drives a quadcopter, `audio.rotor_audio` reads the live
//! synthesized frequencies, brightness, beating range, and per-voice CPU telemetry, and
//! `audio.rotor_audio_probe` evaluates settled parameters and rendered audio metrics offline.

use std::time::Duration;

use regia_agent::{LocalReply, call_local};
use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{Audio, AudioListener, AudioPlugin, AudioSettings, RotorAudioPlugin};
use regia_core::math::Vec3;
use regia_scene::{ScenePlugin, Transform};
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins((ScenePlugin, AudioPlugin, RotorAudioPlugin));
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("rotor-audio-test")) {
        LocalReply::Done(Ok(value)) => value,
        reply => panic!("{method}: {reply:?}"),
    }
}

fn call_err_code(app: &mut App, method: &str, params: Value) -> String {
    match call_local(app.world_mut(), method, params, Some("rotor-audio-test")) {
        LocalReply::Done(Err(e)) => e
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        reply => panic!("{method} expected error, got {reply:?}"),
    }
}

#[test]
fn rotor_audio_agent_methods_drive_read_and_probe_synthesized_parameters() {
    let mut app = app();
    app.world_mut()
        .spawn((AudioListener::default(), Transform::IDENTITY));
    let drone = app
        .world_mut()
        .spawn(Transform::from_translation(Vec3::new(0.0, 1.0, -8.0)))
        .id();

    let set = call(
        &mut app,
        "audio.rotor_audio_set",
        json!({
            "entity": drone.to_bits(),
            "preset": "boosted_drone",
            "blades": 3,
            "pole_count": 14,
            "rotors": [
                { "rpm": 6000, "load": 0.75 },
                { "rpm": 6060, "load": 0.75 },
                { "rpm": 5970, "load": 0.75 },
                { "rpm": 6030, "load": 0.75 }
            ],
            "jet_boost": 0.5,
            "airspeed_mps": 85.0
        }),
    );
    assert_eq!(set["entity"], json!(drone.to_bits()));

    for _ in 0..8 {
        app.update();
        let _ = app
            .world_mut()
            .resource_mut::<Audio>()
            .render_offline(800)
            .expect("offline render");
    }

    let state = call(
        &mut app,
        "audio.rotor_audio",
        json!({ "entity": drone.to_bits() }),
    );
    assert_eq!(state["plugin"], json!(true));
    assert_eq!(state["counts"]["active"], json!(1));
    let drones = state["drones"].as_array().expect("drones array");
    assert_eq!(drones.len(), 1);
    let d = &drones[0];
    assert_eq!(d["voice_live"], json!(true));
    let r0 = &d["params"]["rotors"][0];
    assert!((r0["blade_pass_hz"].as_f64().expect("bpf") - 300.0).abs() < 1.0);
    assert!((r0["electrical_hz"].as_f64().expect("elec") - 700.0).abs() < 1.0);
    assert!(d["params"]["beat_hz_max"].as_f64().expect("beat") > 2.0);
    assert!(d["params"]["jet_boost"]["amplitude"].as_f64().expect("jet") > 0.0);
    assert!(d["params"]["air_wake"]["band_center_hz"].as_f64().expect("wake") > 500.0);
    assert!(d["cpu"]["blocks_rendered"].as_u64().expect("blocks") > 0);
    assert!(d["cpu"]["avg_us_per_frame_16ms"].as_f64().expect("us") >= 0.0);

    // Offline probe with render_ms reports rising brightness with load and CPU cost.
    let low = call(
        &mut app,
        "audio.rotor_audio_probe",
        json!({ "rpm": 6000, "load": 0.1, "render_ms": 40 }),
    );
    let high = call(
        &mut app,
        "audio.rotor_audio_probe",
        json!({ "rpm": 6000, "load": 1.0, "render_ms": 40 }),
    );
    assert!(
        high["render"]["rms_db"].as_f64().expect("rms")
            > low["render"]["rms_db"].as_f64().expect("rms") + 4.0
    );
    assert!(
        high["render"]["spectral_centroid_hz"].as_f64().expect("cent")
            > low["render"]["spectral_centroid_hz"].as_f64().expect("cent") * 1.2
    );
    assert!(high["render"]["cpu"]["frames_rendered"].as_u64().expect("frames") >= 1920);

    // Invalid preset reports documented error code.
    assert_eq!(
        call_err_code(&mut app, "audio.rotor_audio_probe", json!({ "preset": "rocket" })),
        "rotor_audio_unknown_preset"
    );

    // Removal cleans up the voice.
    let _ = call(
        &mut app,
        "audio.rotor_audio_set",
        json!({ "entity": drone.to_bits(), "remove": true }),
    );
    app.update();
    let after = call(&mut app, "audio.rotor_audio", json!({}));
    assert_eq!(after["counts"]["active"], json!(0));
}
