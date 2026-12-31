// SPDX-License-Identifier: MIT-0
//! `--foliage-dynamics` on the showcase's own headless host (`build_headless_app`, the renderer the trailer
//! frames are made with), checked through the agent protocol (spec 141 § 6, § 7.2, rule 8).
//!
//! The script finds the stand's shrubs (`StandShrub`), moves the camera beside them (the trample field is
//! centered on the first camera), and drives a synthetic walker (`foliage.push`, a 1.8 m capsule at 1.5 m/s)
//! through one shrub's stems with paused `play.step` batches. It checks:
//! - the walker's contacts take a T2 slot and bend the stems (`foliage.contacts { debug }` joint corrections), with
//!   every contact point within the solver's 1 cm residual bound;
//! - once the walker is gone the contacts end and the plant leaves T2 (it springs back through its modes);
//! - the walker's trail is stamped in the grass trample field: a lawn's blades recover after its hold and
//!   recovery time while a tall grass's stay bent, and the stamp itself persists.
//!
//! `seeing.screenshot` frames are checked for exposure only (no golden image). A machine without any Vulkan
//! device (not even lavapipe) skips the test with a message.

#![cfg(feature = "agent")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia_agent::client::Client;
use regia_agent::endpoint;
use serde_json::{Value, json};
use showcase::app::{Options, build_headless_app};
use showcase::foliage_stand::{STAND_PLANTS, stand_stems};
use showcase::scene::load_scene;

/// A hang guard only; nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(1200);
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
/// Frames per `play.step` batch during the walk.
const BATCH: u32 = 4;
/// The walker's speed along +Z, m/s.
const WALK_SPEED: f32 = 1.5;
/// How far in front of the shrub the walker starts, meters.
const WALK_START: f32 = 2.0;
/// The walker's simulation ticks (60 Hz): 4 m at 1.5 m/s.
const WALK_TICKS: u32 = 160;
/// The solver's contact residual bound (book/agents/foliage-dynamics.md, "Checks").
const RESIDUAL_BOUND_M: f64 = 0.01;

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("example_scene")
}

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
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

fn translation(client: &mut Client, entity: u64) -> [f32; 3] {
    let got = call(
        client,
        "scene.get_entity",
        json!({ "entity": entity, "components": ["Transform", "StandShrub"] }),
    );
    let t = &got["components"]["Transform"]["value"]["translation"];
    [0, 1, 2].map(|i| t[i].as_f64().unwrap_or(f64::NAN) as f32)
}

fn shrub_index(client: &mut Client, entity: u64) -> Option<u64> {
    let got = call(
        client,
        "scene.get_entity",
        json!({ "entity": entity, "components": ["StandShrub"] }),
    );
    got["components"]["StandShrub"]["value"]["index"].as_u64()
}

fn set_f32(client: &mut Client, entity: u64, component: &str, path: &str, value: f32) {
    call(
        client,
        "scene.set_property",
        json!({ "entity": entity, "component": component, "path": path, "value": value }),
    );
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

/// An offscreen screenshot's RGBA8 pixels, checked for exposure: not black, not blown, not flat.
fn assert_readable_shot(client: &mut Client, what: &str) {
    let answer = call(
        client,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": WIDTH, "height": HEIGHT, "hud": false, "timeout_ms": 300_000 }),
    );
    let bytes = base64_decode(answer["png_base64"].as_str().unwrap_or_default());
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("a PNG");
    let mut pixels = vec![0; reader.output_buffer_size().expect("buffer size")];
    let info = reader.next_frame(&mut pixels).expect("a frame");
    pixels.truncate(info.buffer_size());
    let lumas: Vec<f64> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
        .collect();
    let n = lumas.len().max(1) as f64;
    let mean = lumas.iter().sum::<f64>() / n;
    let deviation = (lumas.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / n).sqrt();
    assert!(
        mean > 8.0 && mean < 240.0,
        "{what}: exposed (mean luma {mean:.1})"
    );
    assert!(
        deviation > 2.0,
        "{what}: not a flat frame (luma deviation {deviation:.2})"
    );
}

/// What one `foliage.contacts { debug }` read says about the walker.
#[derive(Default, Debug)]
struct WalkRead {
    /// Contact records of the walker on the walked shrub.
    on_shrub: usize,
    /// Every contact record.
    contacts: usize,
    /// Plants in T2.
    t2: u64,
    /// The largest joint correction of the walked shrub, radians.
    bend_rad: f64,
    /// The largest contact residual of any T2 plant, meters.
    residual_m: f64,
}

fn read_walk(client: &mut Client, walker: u64, shrub: u64) -> WalkRead {
    let c = call(client, "foliage.contacts", json!({ "debug": true }));
    let records = c["contacts"].as_array().cloned().unwrap_or_default();
    let mut read = WalkRead {
        on_shrub: records
            .iter()
            .filter(|r| r["pusher"].as_u64() == Some(walker) && r["plant"].as_u64() == Some(shrub))
            .count(),
        contacts: records.len(),
        t2: c["counts"]["t2"].as_u64().unwrap_or(0),
        ..WalkRead::default()
    };
    for plant in c["debug"].as_array().cloned().unwrap_or_default() {
        read.residual_m = read
            .residual_m
            .max(plant["residual_m"].as_f64().unwrap_or(f64::NAN));
        if plant["plant"].as_u64() == Some(shrub) {
            for joint in plant["joints"].as_array().cloned().unwrap_or_default() {
                read.bend_rad = read
                    .bend_rad
                    .max(joint["correction_rad"].as_f64().unwrap_or(0.0).abs());
            }
        }
    }
    read
}

/// The trample samples' largest bend and strength and their newest stamp tick, for `class`.
fn trample(client: &mut Client, center: [f32; 2], class: &str) -> (f64, f64, u64, Value) {
    let t = call(
        client,
        "foliage.trample",
        json!({ "center": center, "radius": 0.5, "class": class }),
    );
    let samples = t["samples"].as_array().cloned().unwrap_or_default();
    let bend = samples
        .iter()
        .filter_map(|s| s["bend_deg"].as_f64())
        .fold(0.0, f64::max);
    let strength = samples
        .iter()
        .filter_map(|s| s["strength"].as_f64())
        .fold(0.0, f64::max);
    let tick = samples
        .iter()
        .filter_map(|s| s["tick"].as_u64())
        .max()
        .unwrap_or(0);
    (bend, strength, tick, t["counts"].clone())
}

fn script(client: &mut Client) {
    call(
        client,
        "agent.hello",
        json!({ "client": "showcase-foliage-dynamics", "model": "worker" }),
    );
    // The headless host starts paused: every frame is an explicit `play.step`.
    let _ = client.call("play.pause", json!({}));
    let mut shrubs = Vec::new();
    for _ in 0..240 {
        shrubs = entities_with(client, "StandShrub", 16);
        if shrubs.len() == STAND_PLANTS {
            break;
        }
        call(client, "play.step", json!({ "frames": 1 }));
    }
    assert_eq!(shrubs.len(), STAND_PLANTS, "the stand's shrubs: {shrubs:?}");
    let dynamics = call(client, "foliage.dynamics", json!({}));
    println!("foliage.dynamics at the start: {dynamics}");
    assert_eq!(dynamics["settings"]["field_drives_sway"], false);
    assert_eq!(dynamics["settings"]["t1_distance_m"], 120.0);
    assert_eq!(dynamics["settings"]["t0_modes"], 4);
    // The headless host's tier may hold no T2 slot; the walk is checked at the desktop tier.
    call(client, "foliage.set_dynamics", json!({ "tier": "desktop_high" }));

    // The walked shrub is stand-2; the walker's axis passes 0.45 m east of its root, so the 0.3 m capsule parts the
    // stems leaning east (each tip is 0.32 m out from the root) and never holds a stem's root (within 0.07 m).
    let shrub = shrubs
        .iter()
        .copied()
        .find(|&e| shrub_index(client, e) == Some(2))
        .expect("stand-2");
    let root = translation(client, shrub);
    assert!(root.iter().all(|v| v.is_finite()), "root {root:?}");
    let stems = stand_stems(0.7 * 2.0);
    let path_x = root[0] + 0.45;
    assert!(
        stems.iter().any(|s| (root[0] + s.tip[0] - path_x).abs() < 0.25),
        "a stem tip lies in the walker's path"
    );
    assert!(
        stems.iter().all(|s| (root[0] + s.root[0] - path_x).abs() > 0.3),
        "no stem root lies inside the walker"
    );

    // The camera beside the stand (looking along +Z like the manifest's), so the trample field holds the walk.
    let camera = entities_with(client, "Camera", 4)
        .first()
        .copied()
        .expect("the camera");
    for (axis, v) in ["x", "y", "z"]
        .into_iter()
        .zip([root[0] + 4.0, root[1] + 2.5, root[2] - 7.0])
    {
        set_f32(client, camera, "Transform", &format!("translation.{axis}"), v);
    }
    call(client, "play.step", json!({ "frames": 2 }));
    let before = read_walk(client, u64::MAX, shrub);
    assert_eq!(before.contacts, 0, "nothing touches a shrub before the walk");
    assert_readable_shot(client, "the stand at rest");

    let pushed = call(
        client,
        "foliage.push",
        json!({
            "position": [path_x, root[1] + 0.9, root[2] - WALK_START],
            "radius": 0.3, "half_height": 0.6,
            "velocity": [0.0, 0.0, WALK_SPEED],
            "mass": 70.0, "ticks": WALK_TICKS,
        }),
    );
    let walker = pushed["id"].as_u64().expect("the walker's id");
    let mut frames = 0u32;
    let (mut touched, mut t2_seen, mut bend, mut residual) = (0usize, false, 0.0f64, 0.0f64);
    while frames < WALK_TICKS + 8 {
        call(client, "play.step", json!({ "frames": BATCH }));
        frames += BATCH;
        let read = read_walk(client, walker, shrub);
        if frames <= 4 * BATCH || frames.is_multiple_of(8 * BATCH) {
            // The walk's state, so a walk that never reaches the shrub says why: the walker's
            // ticks left (the clock), the frame's pushers and contacts, and the passes' items.
            let c = call(client, "foliage.contacts", json!({}));
            let d = call(client, "foliage.dynamics", json!({}));
            println!(
                "walk frame {frames}: synthetic {} counts {} cpu_contacts {} passes {}",
                c["synthetic"], c["counts"], c["cpu_contacts"], d["passes"]
            );
        }
        if read.on_shrub > 0 {
            touched += 1;
            t2_seen |= read.t2 > 0;
            bend = bend.max(read.bend_rad);
            residual = residual.max(read.residual_m);
            if touched == 3 {
                assert_readable_shot(client, "the walker parting the shrub");
            }
        }
    }
    println!(
        "walk: {frames} frames, {touched} batches in contact, T2 {t2_seen}, largest bend {bend:.3} rad, \
         largest residual {residual:.4} m"
    );
    assert!(
        touched >= 2,
        "the walker brushes the shrub over several batches ({touched})"
    );
    assert!(t2_seen, "the brushed shrub holds a T2 slot");
    assert!(bend > 0.05, "the stems visibly bend ({bend:.3} rad)");
    assert!(
        residual <= RESIDUAL_BOUND_M,
        "every contact point within 1 cm ({residual:.4} m)"
    );

    // The walker is gone: the contacts end, the shrub rings down and leaves T2.
    let synthetic = call(client, "foliage.contacts", json!({}))["synthetic"].clone();
    assert_eq!(synthetic, json!([]), "the walker expired: {synthetic}");
    let trail = [path_x, root[2]];
    let (lawn_bend, lawn_strength, lawn_tick, counts) = trample(client, trail, "lawn");
    println!("trample right after: lawn bend {lawn_bend:.1} deg, strength {lawn_strength:.3}, {counts}");
    assert!(
        lawn_strength > 0.0,
        "the walker stamped its trail ({lawn_strength})"
    );
    assert!(
        lawn_bend > 10.0,
        "the trail's blades lie bent ({lawn_bend:.1} deg)"
    );

    // 4 s: a lawn (0.5 s hold, 1.5 s recovery) stands again, a tall grass (5 s hold) still lies bent.
    call(client, "play.step", json!({ "frames": 240 }));
    let after = read_walk(client, walker, shrub);
    assert_eq!(after.contacts, 0, "no contact once the walker has gone");
    let dynamics = call(client, "foliage.dynamics", json!({}));
    assert_eq!(
        dynamics["counts"]["contacts"], 0,
        "the run time holds no contact: {}",
        dynamics["counts"]
    );
    assert_eq!(after.bend_rad, 0.0, "the shrub carries no contact correction");
    let (lawn_later, lawn_strength_later, lawn_tick_later, _) = trample(client, trail, "lawn");
    let (tall_later, _, _, _) = trample(client, trail, "tall_grass");
    println!("trample 4 s later: lawn bend {lawn_later:.1} deg, tall grass {tall_later:.1} deg");
    assert!(
        lawn_later < 0.25 * lawn_bend,
        "the lawn recovered ({lawn_later:.1} of {lawn_bend:.1} deg)"
    );
    assert!(
        tall_later > 10.0,
        "the tall grass stays bent ({tall_later:.1} deg)"
    );
    assert_eq!(lawn_tick_later, lawn_tick, "the stamp persists");
    assert_eq!(
        lawn_strength_later, lawn_strength,
        "the stamp's strength persists"
    );
    assert_readable_shot(client, "the stand after the walk");

    // `foliage.clear_trample` stands every blade up.
    let cleared = call(client, "foliage.clear_trample", json!({}));
    assert_eq!(cleared["cleared"], true, "{cleared}");
    let (cleared_bend, ..) = trample(client, trail, "tall_grass");
    assert_eq!(cleared_bend, 0.0, "no stamp after clear_trample");
}

#[test]
fn a_walker_parts_the_stand_and_tramples_the_grass() {
    let scene = load_scene(&example_dir()).expect("the example scene loads");
    let project = regia_test_utils::unique_drive_project("regia-showcase-foliage-dynamics");
    let _ = std::fs::create_dir_all(&project);
    let options = Options {
        size: (WIDTH, HEIGHT),
        plain: true,
        foliage_dynamics: true,
        ..Options::default()
    };
    let mut app = match build_headless_app(Arc::new(scene), options, Some(project.clone())) {
        Ok(app) => app,
        Err(err) => {
            eprintln!("skipped: {err}");
            let _ = std::fs::remove_dir_all(&project);
            return;
        }
    };
    let script_ok = Arc::new(AtomicBool::new(false));
    let flag = script_ok.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let worker = std::thread::Builder::new()
        .name("showcase-foliage-dynamics".into())
        .spawn(move || {
            let mut client = None;
            for _ in 0..3000 {
                if let Ok((advertised, token)) = endpoint::read(&agent_dir)
                    && let Ok(connected) = Client::connect(&advertised.url, token.trim())
                {
                    client = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let Some(mut client) = client else {
                panic!("no endpoint at {}", agent_dir.display());
            };
            // Lavapipe compiles the first frames' pipelines slowly.
            client.set_read_timeout(Some(Duration::from_secs(600))).ok();
            script(&mut client);
            flag.store(true, Ordering::Relaxed);
        })
        .expect("client thread");

    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    app.finish_plugins();
    while !worker.is_finished() && Instant::now() < deadline {
        app.update();
    }
    let joined = worker.join();
    let _ = std::fs::remove_dir_all(&project);
    assert!(joined.is_ok(), "the agent script panicked (see above)");
    assert!(
        script_ok.load(Ordering::Relaxed),
        "the agent script did not finish within {} s",
        SCRIPT_TIMEOUT.as_secs()
    );
}

/// Off (the default), the showcase has no foliage run time and no stand: old runs are unchanged.
#[test]
fn foliage_dynamics_is_off_by_default() {
    use regia::prelude::*;
    for on in [false, true] {
        let scene = load_scene(&example_dir()).expect("the example scene loads");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        regia_app::enable_fixed_step(&mut app, showcase::STEP_HZ);
        app.add_plugins(showcase::app::ShowcasePlugin {
            scene: Arc::new(scene),
            options: Options {
                plain: true,
                foliage_dynamics: on,
                ..Options::default()
            },
        });
        for _ in 0..2 {
            app.update();
        }
        let world = app.world_mut();
        let state = world.contains_resource::<regia_render::foliage_dynamics::FoliageDynamicsState>();
        let trample = world.contains_resource::<regia_terrain::grass::trample_run::GrassTrample>();
        let mut q = world.query::<&showcase::foliage_stand::StandShrub>();
        let stand = q.iter(world).count();
        assert_eq!(state, on, "the foliage run time follows the flag");
        assert_eq!(trample, on, "the grass trample follows the flag");
        assert_eq!(stand, if on { STAND_PLANTS } else { 0 });
    }
}
