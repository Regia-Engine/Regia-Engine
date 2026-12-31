// SPDX-License-Identifier: MIT-0
//! Headless agent-protocol dogfood test for `samples/fps_kit` (ADR-16614, rule 8).
//!
//! Drives `FpsKitSample` through `regia_agent` (`AgentPlugin` + WebSocket `Client`):
//! 1. waits for the range and `FpsWeaponRig` via `play.wait_until`;
//! 2. sets deterministic parameters via `fps_kit.set_params`;
//! 3. captures a hip-fire screenshot via `seeing.screenshot` (`target: "offscreen"`);
//! 4. toggles ADS via `fps_kit.action { aiming: true }`, steps frames, checks `play.expect` on
//!    `FpsWeaponState.ads_alpha`, and captures an ADS screenshot;
//! 5. fires 5 shots with a fixed seed via `fps_kit.action`, verifies `play.expect` on
//!    `FpsWeaponState.recoil_aim_pitch`, and verifies bit-exact repeatability on a second burst;
//! 6. writes screenshots into `FPS_KIT_SHOTS_DIR` when that environment variable is set.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fps_kit::FpsKitSample;
use regia::prelude::*;
use regia_agent::client::Client;
use regia_agent::endpoint;
use serde_json::{Value, json};

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(300);
const SHOT_WIDTH: u32 = 640;
const SHOT_HEIGHT: u32 = 360;

fn render_app(project: PathBuf) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        regia_render::RenderPlugin { headless: true },
        FpsKitSample,
    ))
    .add_plugins(regia_agent::AgentPlugin)
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project),
    })
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
    .insert_resource(FixedTime::default());
    app.world_mut().spawn(regia_platform::PrimaryWindow);
    app
}

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

fn base64_decode(text: &str) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut acc) = (0u32, 0u32);
    for v in text.bytes().filter_map(value) {
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn decode_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader.next_frame(&mut buf).expect("png frame");
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

fn screenshot(client: &mut Client, save_name: &str) -> Vec<u8> {
    let reply = call(
        client,
        "seeing.screenshot",
        json!({
            "target": "offscreen",
            "width": SHOT_WIDTH,
            "height": SHOT_HEIGHT,
            "hud": false,
            "timeout_ms": 240_000,
        }),
    );
    let b64 = reply["png_base64"].as_str().expect("png_base64");
    let bytes = base64_decode(b64);
    if let Ok(dir) = std::env::var("FPS_KIT_SHOTS_DIR") {
        let dir = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(save_name);
        std::fs::write(&path, &bytes).expect("write shot png");
    }
    bytes
}

fn luma_stats(rgba: &[u8]) -> (f64, f64) {
    let lumas: Vec<f64> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
        .collect();
    let n = lumas.len().max(1) as f64;
    let mean = lumas.iter().sum::<f64>() / n;
    let var = lumas.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / n;
    (mean, var.sqrt())
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    (sum as f64 / n as f64) as f32
}

#[test]
fn fps_kit_headless_agent_dogfood_hip_ads_and_recoil() {
    if let Err(err) = regia_render::RenderDevice::headless() {
        eprintln!("fps_kit agent_dogfood skipped: no headless Vulkan device available ({err})");
        return;
    }

    let project = regia_test_utils::unique_drive_project("fps_kit_dogfood");
    let agent_dir = endpoint::agent_dir(&project);
    let script_ok = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&script_ok);

    let worker = std::thread::Builder::new()
        .name("fps-kit-agent-dogfood".into())
        .spawn(move || {
            let mut client = None;
            for _ in 0..2000 {
                if let Ok((advertised, token)) = endpoint::read(&agent_dir)
                    && let Ok(connected) = Client::connect(&advertised.url, &token)
                {
                    client = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut client = client.unwrap_or_else(|| {
                panic!("no agent endpoint at {}", agent_dir.display());
            });
            call(
                &mut client,
                "agent.hello",
                json!({ "client": "fps-kit-dogfood", "model": "worker" }),
            );

            // 1. Wait until the weapon rig exists.
            let listed = call(
                &mut client,
                "scene.query_entities",
                json!({ "component": "FpsWeaponRig", "limit": 4 }),
            );
            let weapon = listed["entities"][0]["entity"]
                .as_u64()
                .expect("FpsWeaponRig entity");

            let ready = call(
                &mut client,
                "play.wait_until",
                json!({
                    "condition": {
                        "entity": { "component": "FpsWeaponRig" },
                        "component": "FpsWeaponRig",
                        "path": "enabled",
                        "op": "eq",
                        "value": true
                    },
                    "timeout_ms": 30_000
                }),
            );
            assert_eq!(ready["satisfied"], true, "FpsWeaponRig ready: {ready}");

            // Pause time so stepping is deterministic.
            call(&mut client, "play.pause", json!({}));

            // 2. Set deterministic kit params and fixed recoil seed.
            let params_reply = call(
                &mut client,
                "fps_kit.set_params",
                json!({
                    "entity": weapon,
                    "recoil_seed": 424242,
                    "sway": {
                        "breath_amplitude_y": 0.0,
                        "breath_amplitude_x": 0.0,
                        "breath_amplitude_pitch": 0.0
                    },
                    "ads": { "ads_in_secs": 0.16, "ads_out_secs": 0.16 }
                }),
            );
            assert_eq!(params_reply["after"]["recoil"]["seed"], 424242);

            call(&mut client, "play.step", json!({ "frames": 4 }));

            // 3. Hip screenshot.
            let hip_png = screenshot(&mut client, "hip.png");
            let (hw, hh, hip_rgba) = decode_rgba(&hip_png);
            assert_eq!((hw, hh), (SHOT_WIDTH, SHOT_HEIGHT));
            let (hip_mean, hip_dev) = luma_stats(&hip_rgba);
            assert!(
                hip_mean > 5.0 && hip_dev > 3.0,
                "hip shot must be non-flat (mean={hip_mean:.2}, dev={hip_dev:.2})"
            );

            // 4. Aim down sights, step through blend, expect ads_alpha >= 0.99, capture ADS shot.
            call(
                &mut client,
                "fps_kit.action",
                json!({ "entity": weapon, "aiming": true }),
            );
            call(&mut client, "play.step", json!({ "frames": 18 }));

            let ads_expect = call(
                &mut client,
                "play.expect",
                json!({
                    "assertions": [{
                        "name": "ads_alpha_full",
                        "condition": {
                            "entity": { "component": "FpsWeaponRig" },
                            "component": "FpsWeaponState",
                            "path": "ads_alpha",
                            "op": "gte",
                            "value": 0.99
                        }
                    }]
                }),
            );
            assert_eq!(ads_expect["pass"], true, "ads_alpha expect: {ads_expect}");

            let ads_png = screenshot(&mut client, "ads.png");
            let (aw, ah, ads_rgba) = decode_rgba(&ads_png);
            assert_eq!((aw, ah), (SHOT_WIDTH, SHOT_HEIGHT));
            let (ads_mean, ads_dev) = luma_stats(&ads_rgba);
            assert!(
                ads_mean > 5.0 && ads_dev > 3.0,
                "ADS shot must be non-flat (mean={ads_mean:.2}, dev={ads_dev:.2})"
            );
            let diff = mean_abs_diff(&hip_rgba, &ads_rgba);
            assert!(
                diff > 2.0,
                "hip vs ADS screenshots must visually differ (mean abs channel diff = {diff:.3})"
            );

            // 5. Fire 5 shots with fixed seed 424242 and verify via fps_kit.state + play.expect.
            call(
                &mut client,
                "fps_kit.action",
                json!({ "entity": weapon, "fire_shots": 5, "seed": 424242 }),
            );
            call(&mut client, "play.step", json!({ "frames": 6 }));

            let st_burst1 = call(&mut client, "fps_kit.state", json!({ "entity": weapon }));
            assert_eq!(st_burst1["recoil"]["total_shots"], 5);
            let pitch1 = st_burst1["recoil"]["aim_pitch"].as_f64().expect("aim_pitch") as f32;
            let yaw1 = st_burst1["recoil"]["aim_yaw"].as_f64().expect("aim_yaw") as f32;
            assert!(
                pitch1 > 0.04,
                "5 shots must accumulate positive aim pitch recoil, got {pitch1}"
            );

            let expect_recoil = call(
                &mut client,
                "play.expect",
                json!({
                    "assertions": [
                        {
                            "name": "recoil_aim_pitch_positive",
                            "condition": {
                                "entity": { "component": "FpsWeaponRig" },
                                "component": "FpsWeaponState",
                                "path": "recoil_aim_pitch",
                                "op": "gt",
                                "value": 0.04
                            }
                        },
                        {
                            "name": "recoil_total_shots_five",
                            "condition": {
                                "entity": { "component": "FpsWeaponRig" },
                                "component": "FpsWeaponState",
                                "path": "recoil_total_shots",
                                "op": "eq",
                                "value": 5
                            }
                        }
                    ]
                }),
            );
            assert_eq!(expect_recoil["pass"], true, "recoil expect: {expect_recoil}");

            let _post_fire = screenshot(&mut client, "ads_post_fire.png");

            // Repeat with the exact same seed and verify bit-identical recoil accumulator.
            call(
                &mut client,
                "fps_kit.action",
                json!({ "entity": weapon, "fire_shots": 5, "seed": 424242 }),
            );
            call(&mut client, "play.step", json!({ "frames": 6 }));
            let st_burst2 = call(&mut client, "fps_kit.state", json!({ "entity": weapon }));
            let pitch2 = st_burst2["recoil"]["aim_pitch"].as_f64().expect("aim_pitch") as f32;
            let yaw2 = st_burst2["recoil"]["aim_yaw"].as_f64().expect("aim_yaw") as f32;
            assert_eq!(
                pitch1.to_bits(),
                pitch2.to_bits(),
                "same seed must yield bit-identical recoil pitch"
            );
            assert_eq!(
                yaw1.to_bits(),
                yaw2.to_bits(),
                "same seed must yield bit-identical recoil yaw"
            );

            call(&mut client, "play.resume", json!({}));
            flag.store(true, Ordering::Relaxed);
        })
        .expect("agent worker thread");

    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    let mut app = render_app(project.clone());
    app.finish_plugins();
    while !worker.is_finished() && Instant::now() < deadline {
        app.update();
    }
    let joined = worker.join();
    let _ = std::fs::remove_dir_all(&project);
    assert!(joined.is_ok(), "fps_kit agent dogfood worker panicked");
    assert!(
        script_ok.load(Ordering::Relaxed),
        "fps_kit agent dogfood did not complete within {} s",
        SCRIPT_TIMEOUT.as_secs()
    );
}
