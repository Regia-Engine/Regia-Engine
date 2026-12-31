// SPDX-License-Identifier: MIT-0
//! The character brushes through the shrub row, seen and checked through the agent protocol
//! (spec 141 § 6 foliage contact, rule 8). The script walks the player from just in front of the
//! row through it with a held `KeyW`, one fixed batch of `play.step` frames at a time, and reads
//! `foliage.contacts` after every batch: no contact before the walk, contacts between the
//! character (with no foliage component of its own) and the shrubs while it passes, a T2 slot for
//! a touched shrub, and none once it has gone. `seeing.screenshot` frames (offscreen, lavapipe in
//! CI) are checked for exposure only; there is no golden image.
//!
//! With `REGIA_FOLIAGE_CAPTURE_DIR` set, 320 × 180 frames are also written there (`walk_NNNN.png`,
//! every fourth frame of the walk and every eighth after it: a frame sequence for review). A
//! machine without any Vulkan device skips the test with a message.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia::prelude::*;
use regia_agent::client::Client;
use regia_agent::endpoint;
use serde_json::{Value, json};
use third_person::ThirdPersonSample;
use third_person::foliage_fx::{ROW_Z, SHRUBS};

/// A hang guard only; nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(900);
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
/// Frames per `play.step` batch while walking.
const BATCH: u32 = 2;
/// Where the walk starts, in front of the row (the row is at [`ROW_Z`]).
const START_Z: f32 = -1.6;

fn render_app(project: PathBuf) -> App {
    let mut app = App::new();
    app.insert_resource(regia_framework::prelude::GameFlowSettings {
        skip_main_menu: true,
        ..Default::default()
    })
    .insert_resource(third_person::SampleDataDir(project.join(".data")));
    app.add_plugins((
        MinimalPlugins,
        regia_render::RenderPlugin { headless: true },
        ThirdPersonSample,
    ))
    .add_plugins(regia_agent::AgentPlugin)
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project),
    })
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app.world_mut().spawn(regia_platform::PrimaryWindow);
    app
}

/// One agent call. The protocol budgets mutating calls (`F0007`, 50 a second) and refuses an
/// over-budget call before it runs; the paused `play.step` batches can outrun that budget on a
/// fast host, so a refused call waits and is sent again. Nothing asserts on time.
fn call(client: &mut Client, method: &str, params: Value) -> Value {
    for _ in 0..100 {
        match client.call(method, params.clone()) {
            Ok(value) => return value,
            Err(err) if format!("{err:?}").contains("F0007") => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(err) => panic!("{method} failed: {err:?}"),
        }
    }
    panic!("{method}: still rate limited after 100 tries");
}

fn read_token(project: &std::path::Path) -> String {
    std::fs::read_to_string(endpoint::agent_dir(project).join("token")).expect("token file")
}

fn wait_until(client: &mut Client, condition: Value) -> Value {
    call(
        client,
        "play.wait_until",
        json!({ "condition": condition, "timeout_ms": 120_000 }),
    )
}

fn key(client: &mut Client, key: &str, state: &str) {
    call(
        client,
        "play.inject_input",
        json!({ "events": [{ "type": "key", "key": key, "state": state }] }),
    );
}

fn entities_with(client: &mut Client, component: &str, limit: u32) -> Vec<u64> {
    let listed = call(
        client,
        "scene.query_entities",
        json!({ "component": component, "limit": limit }),
    );
    listed["entities"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("entity").and_then(Value::as_u64))
                .collect()
        })
        .unwrap_or_default()
}

fn set_f32(client: &mut Client, entity: u64, component: &str, path: &str, value: f32) {
    call(
        client,
        "scene.set_property",
        json!({ "entity": entity, "component": component, "path": path, "value": value }),
    );
}

fn character_z(client: &mut Client, character: u64) -> f32 {
    let got = call(
        client,
        "scene.get_entity",
        json!({ "entity": character, "components": ["Transform"] }),
    );
    got["components"]["Transform"]["value"]["translation"][2]
        .as_f64()
        .unwrap_or(f64::NAN) as f32
}

/// Standard base64 (the screenshot's `png_base64`) to bytes.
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

/// An offscreen screenshot (no HUD): the PNG bytes and its RGBA8 pixels.
fn shot(client: &mut Client) -> (Vec<u8>, Vec<u8>) {
    let answer = call(
        client,
        "seeing.screenshot",
        json!({
            "target": "offscreen",
            "width": WIDTH,
            "height": HEIGHT,
            "hud": false,
            "timeout_ms": 300_000,
        }),
    );
    assert_eq!(answer["width"], WIDTH, "{answer}");
    let bytes = base64_decode(answer["png_base64"].as_str().unwrap_or_default());
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes.clone()));
    let mut reader = decoder.read_info().expect("a PNG");
    let mut pixels = vec![0; reader.output_buffer_size().expect("buffer size")];
    let info = reader.next_frame(&mut pixels).expect("a frame");
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    pixels.truncate(info.buffer_size());
    (bytes, pixels)
}

/// Mean and standard deviation of the Rec. 709 luma (0..255).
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

fn assert_readable(rgba: &[u8], what: &str) {
    let (mean, deviation) = luma_stats(rgba);
    assert!(
        mean > 8.0 && mean < 240.0,
        "{what}: exposed (mean luma {mean:.1})"
    );
    assert!(
        deviation > 4.0,
        "{what}: not a flat frame (luma deviation {deviation:.2})"
    );
}

/// Writes `bytes` to `dir/name` atomically (tmp + rename).
fn write_atomic(dir: &std::path::Path, name: &str, bytes: &[u8]) {
    let tmp = dir.join(format!("{name}.tmp"));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(name));
    }
}

/// What one `foliage.contacts` read says about the walk.
struct ContactRead {
    /// Contact records between the character and a shrub.
    character_on_shrub: usize,
    /// Every contact record.
    contacts: usize,
    /// Plants in T2 this frame.
    t2: u64,
}

fn read_contacts(client: &mut Client, character: u64, shrubs: &[u64]) -> ContactRead {
    let c = call(client, "foliage.contacts", json!({}));
    let records = c["contacts"].as_array().cloned().unwrap_or_default();
    let character_on_shrub = records
        .iter()
        .filter(|r| {
            r["pusher"].as_u64() == Some(character)
                && r["plant"].as_u64().is_some_and(|p| shrubs.contains(&p))
        })
        .count();
    ContactRead {
        character_on_shrub,
        contacts: records.len(),
        t2: c["counts"]["t2"].as_u64().unwrap_or(0),
    }
}

#[test]
fn the_character_brushes_through_the_shrub_row() {
    if let Err(err) = regia_render::RenderDevice::headless() {
        eprintln!("skipped: no Vulkan device for the offscreen capture ({err})");
        return;
    }
    let capture = std::env::var_os("REGIA_FOLIAGE_CAPTURE_DIR").map(PathBuf::from);
    if let Some(dir) = &capture {
        std::fs::create_dir_all(dir).expect("capture dir");
    }
    let project = regia_test_utils::unique_drive_project("regia-third-person-foliage");
    let _ = std::fs::create_dir_all(&project);
    let script_ok = Arc::new(AtomicBool::new(false));
    let flag = script_ok.clone();
    let script_project = project.clone();
    let agent_dir = endpoint::agent_dir(&project);

    let script = std::thread::Builder::new()
        .name("third-person-foliage".into())
        .spawn(move || {
            let mut client = None;
            for _ in 0..2000 {
                if let Ok((advertised, _token)) = endpoint::read(&agent_dir)
                    && let Ok(connected) = Client::connect(&advertised.url, &read_token(&script_project))
                {
                    client = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let Some(mut client) = client else {
                panic!("no endpoint at {}", agent_dir.display());
            };
            call(
                &mut client,
                "agent.hello",
                json!({ "client": "third-person-foliage", "model": "worker" }),
            );
            let presented = wait_until(
                &mut client,
                json!({ "entity": { "component": "SampleState" }, "component": "SampleState",
                        "path": "total", "op": "eq", "value": 8 }),
            );
            assert_eq!(presented["satisfied"], true, "level presented: {presented}");
            let grounded = wait_until(
                &mut client,
                json!({ "entity": { "component": "Character" }, "component": "CharacterState",
                        "path": "grounded", "op": "eq", "value": true }),
            );
            assert_eq!(grounded["satisfied"], true, "settled: {grounded}");

            let character = entities_with(&mut client, "Character", 4)
                .first()
                .copied()
                .expect("the player character");
            let shrubs = entities_with(&mut client, "Shrub", 16);
            assert_eq!(shrubs.len(), SHRUBS, "the row's shrubs: {shrubs:?}");
            let dynamics = call(&mut client, "foliage.dynamics", json!({}));
            println!("foliage.dynamics at the start: {dynamics}");

            // Paused from here: every frame is an explicit `play.step`. The character stands on
            // the start's walk line, 1.9 m in front of the row, facing it (yaw 0 looks down -Z).
            call(&mut client, "play.pause", json!({}));
            for axis in ["x", "y", "z"] {
                set_f32(
                    &mut client,
                    character,
                    "CharacterState",
                    &format!("velocity.{axis}"),
                    0.0,
                );
            }
            set_f32(&mut client, character, "Transform", "translation.x", -4.0);
            set_f32(&mut client, character, "Transform", "translation.y", 1.3);
            set_f32(&mut client, character, "Transform", "translation.z", START_Z);
            call(&mut client, "play.step", json!({ "frames": 60 }));
            let before = read_contacts(&mut client, character, &shrubs);
            assert_eq!(before.contacts, 0, "nothing touches a shrub before the walk");
            let (png0, still) = shot(&mut client);
            assert_readable(&still, "standing in front of the row");
            if let Some(dir) = &capture {
                write_atomic(dir, "walk_0000.png", &png0);
            }

            // Walk through the row and 1.5 m past it.
            key(&mut client, "KeyW", "pressed");
            let mut frame = 0u32;
            let mut touched_batches = 0usize;
            let mut most = 0usize;
            let mut t2_seen = false;
            let mut z = START_Z;
            while z > ROW_Z - 1.5 && frame < 600 {
                call(&mut client, "play.step", json!({ "frames": BATCH }));
                frame += BATCH;
                let read = read_contacts(&mut client, character, &shrubs);
                if read.character_on_shrub > 0 {
                    touched_batches += 1;
                    t2_seen |= read.t2 > 0;
                    if read.character_on_shrub > most {
                        most = read.character_on_shrub;
                        let (_, pixels) = shot(&mut client);
                        assert_readable(&pixels, "brushing through the row");
                    }
                }
                if let Some(dir) = &capture
                    && frame.is_multiple_of(4)
                {
                    let (png, _) = shot(&mut client);
                    write_atomic(dir, &format!("walk_{frame:04}.png"), &png);
                }
                z = character_z(&mut client, character);
            }
            key(&mut client, "KeyW", "released");
            println!(
                "walked {frame} frames to z {z:.2}: {touched_batches} batches with character-shrub contacts, \
                 at most {most} records, T2 seen {t2_seen}"
            );
            assert!(
                z <= ROW_Z - 1.5,
                "the character walked through the row (z {z:.2})"
            );
            assert!(
                touched_batches >= 2,
                "the character brushes the shrubs over several batches ({touched_batches})"
            );
            assert!(t2_seen, "a brushed shrub holds a T2 slot");

            // Standing past the row: no contact; frames while the shrubs ring down.
            for _ in 0..60 {
                call(&mut client, "play.step", json!({ "frames": BATCH }));
                frame += BATCH;
                if let Some(dir) = &capture
                    && frame.is_multiple_of(8)
                {
                    let (png, _) = shot(&mut client);
                    write_atomic(dir, &format!("walk_{frame:04}.png"), &png);
                }
            }
            let after = read_contacts(&mut client, character, &shrubs);
            assert_eq!(after.contacts, 0, "no contact once the character has gone");
            let (_, gone) = shot(&mut client);
            assert_readable(&gone, "past the row");
            call(&mut client, "play.resume", json!({}));
            flag.store(true, Ordering::Relaxed);
        })
        .expect("client thread");

    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    let mut app = render_app(project.clone());
    app.finish_plugins();
    while !script.is_finished() && Instant::now() < deadline {
        app.update();
    }
    let joined = script.join();
    let _ = std::fs::remove_dir_all(&project);
    assert!(joined.is_ok(), "the agent script panicked (see above)");
    assert!(
        script_ok.load(Ordering::Relaxed),
        "the agent script did not finish within {} s",
        SCRIPT_TIMEOUT.as_secs()
    );
}
