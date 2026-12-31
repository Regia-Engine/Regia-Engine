// SPDX-License-Identifier: MPL-2.0
//! The offline re-render of a live take, on lavapipe: a game is played and recorded to a `.frec`
//! (`demo.record_start`, `demo.record_stop`), then `demo.play { path, start: "render_out" }` arms
//! the next `render.out_start`, which plays the recording from tick 0. One job sets the layout, the
//! HUD switch, the bit depth or EXR, an audio stem, an AOV and a time map together; it runs twice
//! and both runs give the same frames, AOVs and stem.
//!
//! The 9:16 frame is rendered natively. With `horizontal_plus` on it keeps the 16:9 frame's
//! horizontal field of view, so it shows markers above and below the 16:9 frame, and a marker at the
//! side that a 9:16 crop of the 16:9 frame would cut off.
//!
//! The combinations `render.out_start` refuses answer an error that names them.
//!
//! Nothing asserts on wall time.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia::audio::{Audio, AudioPlugin, AudioSettings, PlaybackParams, SoundAsset, SoundClip};
use regia::prelude::*;
use regia_agent::client::{Client, ClientError};
use regia_agent::endpoint;
use regia_app::enable_fixed_step;
use regia_framework::demo_world::{DemoTracked, DemoWorldPlugin};
use regia_framework::input_recording::{InputRecordingSet, load_frec};
use regia_input::{ActionKind, Actions, InputConfig, InputPlugin};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex,
    MeshRenderer, PostSettings, RenderOutHud, RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// A hang guard only: nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(900);
const CALL_TIMEOUT_MS: u64 = 60_000;
/// The recording and the output both run at 60 per second.
const RATE: u32 = 60;
/// Steps of thrust in the live take.
const TAKE_STEPS: u64 = 16;
/// Delivered frames of each re-render.
const FRAMES: u64 = 12;
/// The camera's distance from the plane the quads stand on, and its vertical field of view at 16:9.
const CAMERA_Z: f32 = 3.0;
const FOV_Y: f32 = 0.9;
/// Where the green marker quads stand, in meters on that plane.
const ABOVE: [f32; 2] = [0.0, 3.0];
const BELOW: [f32; 2] = [0.0, -3.0];
const SIDE: [f32; 2] = [1.9, 0.0];

/// The quad the recorded input flies.
#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
struct Flyer;

/// Flies the quad with the recorded action. The quad passing x = -0.9 plays a short burst, so the
/// sound belongs to the take as the picture does.
fn fly(actions: Res<Actions>, mut audio: ResMut<Audio>, mut flyers: Query<&mut Transform, With<Flyer>>) {
    let thrust = actions.value("Thrust").x;
    for mut transform in &mut flyers {
        let before = transform.translation.x;
        transform.translation.x += thrust * 0.05;
        if before < -0.9 && transform.translation.x >= -0.9 {
            let clip = SoundClip::new(vec![0.5; 960], 48_000).expect("a valid clip");
            let params = PlaybackParams {
                bus: Some("Sfx".into()),
                ..PlaybackParams::default()
            };
            if let Err(error) = audio.play_asset(&SoundAsset::from_clip(&clip), params) {
                panic!("play: {error}");
            }
        }
    }
}

fn place(mut flyers: Query<(&Transform, &mut GlobalTransform), With<Flyer>>) {
    for (transform, mut global) in &mut flyers {
        *global = GlobalTransform(transform.compute_affine());
    }
}

fn quad(half: f32) -> Arc<CpuMesh> {
    let vertex = |x: f32, y: f32| LabVertex::from_pos_normal_uv([x, y, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]);
    Arc::new(CpuMesh {
        vertices: vec![
            vertex(-half, -half),
            vertex(half, -half),
            vertex(half, half),
            vertex(-half, half),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

fn paint(base_color: [f32; 4]) -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial {
        base_color,
        roughness: 1.0,
        metallic: 0.0,
        ..CpuMaterial::default()
    })
}

fn settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::Fxaa;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.depth_prepass = false;
    settings.profile.horizontal_plus = true;
    settings
}

/// A paused headless game: the flyer, three still markers, a mixer and the live demo driver.
fn game(project: &Path) -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        AudioPlugin,
        InputPlugin::new(InputConfig::new().action("Thrust", ActionKind::Axis1D)),
        DemoWorldPlugin,
        regia_agent::AgentPlugin,
    ))
    .register_type::<Transform>()
    .register_type::<Flyer>()
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.to_path_buf()),
    });
    enable_fixed_step(&mut app, f64::from(RATE));
    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);
    app.insert_resource(settings());
    app.insert_resource(Environment::new(false, 18_000.0).with_double_sided(true));
    app.add_systems(FixedUpdate, fly.after(InputRecordingSet))
        .add_systems(PostUpdate, place);

    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, CAMERA_Z));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            fov_y: FOV_Y,
            clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
            ..Camera::default()
        },
    ));
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        DirectionalLight {
            direction: [0.0, 0.0, -1.0],
            color: [1.0, 1.0, 1.0],
            illuminance: 60_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
    let start = Transform::from_translation(regia_core::math::Vec3::new(-1.0, 0.0, 0.0));
    app.world_mut().spawn((
        DemoTracked,
        Flyer,
        start,
        GlobalTransform(start.compute_affine()),
        MeshRenderer::new(quad(0.35), paint([0.9, 0.3, 0.1, 1.0])),
    ));
    for [x, y] in [ABOVE, BELOW, SIDE] {
        let at = Transform::from_translation(regia_core::math::Vec3::new(x, y, 0.0));
        app.world_mut().spawn((
            at,
            GlobalTransform(at.compute_affine()),
            MeshRenderer::new(quad(0.5), paint([0.05, 0.9, 0.05, 1.0])),
        ));
    }
    app
}

/// Runs `script` against the app's agent while the app updates; returns the project folder.
fn run(tag: &str, host: impl FnOnce(&mut App), script: impl FnOnce(&mut Client, &Path) + Send + 'static) {
    let project = regia_test_utils::unique_drive_project(&format!("render-out-live-take-{tag}"));
    std::fs::create_dir_all(&project).expect("project dir");
    let mut app = game(&project);
    host(&mut app);

    let ok = Arc::new(AtomicBool::new(false));
    let flag = ok.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let root = project.clone();
    let thread = std::thread::Builder::new()
        .name(format!("render-out-live-take-{tag}"))
        .spawn(move || {
            let deadline = Instant::now() + SCRIPT_TIMEOUT;
            let mut client = None;
            while Instant::now() < deadline {
                if let Ok((advertised, _)) = endpoint::read(&agent_dir)
                    && let Ok(token) = std::fs::read_to_string(agent_dir.join("token"))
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
            script(&mut client, &root);
            flag.store(true, Ordering::Relaxed);
        })
        .expect("spawn script");

    app.finish_plugins();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !ok.load(Ordering::Relaxed) && !thread.is_finished() && Instant::now() < deadline {
        app.update();
    }
    thread.join().expect("script finished");
    let _ = std::fs::remove_dir_all(&project);
}

fn call(client: &mut Client, method: &str, mut params: Value) -> Value {
    params["timeout_ms"] = json!(CALL_TIMEOUT_MS);
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

/// Polls `method` until `done` accepts its answer.
fn wait(client: &mut Client, method: &str, params: &Value, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    loop {
        let answer = call(client, method, params.clone());
        if done(&answer) {
            return answer;
        }
        assert!(Instant::now() < deadline, "{method} never settled: {answer}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Plays the game for [`TAKE_STEPS`] steps and saves what was played to `takes/flight.frec`.
fn record_live_take(client: &mut Client, project: &Path) {
    call(
        client,
        "demo.record_start",
        json!({ "level": "yard", "seed": 42, "tick_rate_hz": RATE, "keyframe_interval": 10 }),
    );
    wait(client, "demo.status", &json!({}), |s| s["mode"] == "recording");
    call(
        client,
        "play.inject_input",
        json!({ "actions": [
            { "action": "Thrust", "value": [1.0, 0.0, 0.0], "duration_frames": TAKE_STEPS },
        ] }),
    );
    call(client, "play.step", json!({ "frames": TAKE_STEPS }));
    call(client, "demo.record_stop", json!({ "path": "takes/flight.frec" }));
    let stopped = wait(client, "demo.status", &json!({}), |s| s["mode"] != "recording");
    assert_eq!(stopped["last_error"], Value::Null, "{stopped}");
    let take = load_frec(&project.join("takes/flight.frec")).expect("a readable .frec");
    assert!(
        take.keyframes
            .iter()
            .any(|key| key.tick == 0 && !key.snapshot_hex.is_empty()),
        "the take holds the world at tick 0"
    );
    assert!(take.len() as u64 >= FRAMES, "the take covers the re-render");
}

/// Arms the take and renders it with every option of the contract set in one job; returns the
/// manifest.
fn rerender(client: &mut Client, project: &Path, name: &str, size: [u32; 2], depth: &Value) -> Value {
    let armed = call(
        client,
        "demo.play",
        json!({ "path": "takes/flight.frec", "start": "render_out" }),
    );
    assert_eq!(
        armed["armed"], true,
        "`demo.play` must arm the next render-out, not play now: {armed}"
    );
    let mut params = json!({
        "out": format!("renders/{name}"), "name": name, "frames": FRAMES, "fps": RATE,
        "width": size[0], "height": size[1],
        "layout": if size[0] >= size[1] { "landscape" } else { "portrait" },
        "hud": false,
        "audio": { "format": "pcm16", "stems": ["Sfx"] },
        "aovs": ["depth"],
        "time_map": [{ "frame": 0, "scale": 0.5 }],
    });
    params
        .as_object_mut()
        .expect("object")
        .extend(depth.as_object().expect("object").clone());
    let job = call(client, "render.out_start", params)["job"]
        .as_u64()
        .expect("job id");
    let done = wait(client, "render.out_progress", &json!({ "job": job }), |p| {
        p["status"] != "running" && p["status"] != "cancelling"
    });
    assert_eq!(done["status"], "done", "{done}");
    let manifest = project.join(format!("renders/{name}/{name}_render_out.json"));
    serde_json::from_slice(&std::fs::read(manifest).expect("manifest")).expect("manifest json")
}

/// The top eight bits of the RGB at a point of the marker plane in a 16-bit PNG, `None` when the
/// point is outside the frame. `half` is the half width and half height the frame covers there.
fn color_at(path: &Path, half: [f32; 2], at: [f32; 2]) -> Option<[u8; 3]> {
    if at[0].abs() >= half[0] || at[1].abs() >= half[1] {
        return None;
    }
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .expect("png header");
    assert_eq!(reader.info().bit_depth, png::BitDepth::Sixteen);
    let mut buf = vec![0; reader.output_buffer_size().expect("size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    let x = ((at[0] / half[0] * 0.5 + 0.5) * info.width as f32) as usize;
    let y = ((0.5 - at[1] / half[1] * 0.5) * info.height as f32) as usize;
    let pixel = y * info.line_size + x * info.color_type.samples() * 2;
    Some([buf[pixel], buf[pixel + 2], buf[pixel + 4]])
}

fn is_marker(color: Option<[u8; 3]>) -> bool {
    color.is_some_and(|[r, g, b]| g > r.saturating_add(30) && g > b.saturating_add(30))
}

fn first_frame(project: &Path, name: &str) -> PathBuf {
    project.join(format!("renders/{name}/{name}_000000.png"))
}

#[test]
fn a_live_take_renders_offline_twice_alike_in_16_9_and_9_16() {
    run(
        "twice",
        |_| {},
        |client, project| {
            record_live_take(client, project);
            let sixteen = json!({ "bit_depth": 16 });
            let exr = json!({ "format": "exr" });
            for (name, size, depth) in [
                ("wide16", [128, 72], &sixteen),
                ("tall16", [72, 128], &sixteen),
                ("wide_exr", [128, 72], &exr),
                ("tall_exr", [72, 128], &exr),
            ] {
                let a = rerender(client, project, &format!("{name}_a"), size, depth);
                let b = rerender(client, project, &format!("{name}_b"), size, depth);
                let frames = a["frame_hashes"].as_array().expect("frame hashes");
                assert_eq!(frames.len() as u64, FRAMES, "{name}");
                assert_ne!(
                    frames.first(),
                    frames.last(),
                    "{name}: the recorded input moves the quad"
                );
                assert_eq!(a["frame_hashes"], b["frame_hashes"], "{name}: frames");
                let depths = &a["aov"]["frame_hashes"]["depth"];
                assert_eq!(depths.as_array().map(|d| d.len() as u64), Some(FRAMES), "{name}");
                assert_eq!(*depths, b["aov"]["frame_hashes"]["depth"], "{name}: depth");
                let stem = &a["audio"]["stems"][0];
                assert_eq!(stem["bus"], "Sfx", "{name}");
                assert_eq!(stem["hash"], b["audio"]["stems"][0]["hash"], "{name}: stem");
                let wav = std::fs::read(project.join(format!("renders/{name}_a/{name}_a_audio_Sfx.wav")))
                    .expect("stem file");
                assert!(
                    wav[44..].iter().any(|byte| *byte != 0),
                    "{name}: the take's burst is in the stem"
                );
            }

            // What each frame covers on the marker plane: the horizontal half extent is the same.
            let half_y = (FOV_Y * 0.5).tan() * CAMERA_Z;
            let half_x = half_y * 16.0 / 9.0;
            let wide = [half_x, half_y];
            let tall = [half_x, half_x * 16.0 / 9.0];
            let cropped_half_x = half_y * 9.0 / 16.0;
            assert!(ABOVE[1] > half_y);
            assert!(-BELOW[1] > half_y);
            assert!(SIDE[0] > cropped_half_x);

            let landscape = first_frame(project, "wide16_a");
            let portrait = first_frame(project, "tall16_a");
            assert!(
                is_marker(color_at(&landscape, wide, SIDE)),
                "16:9: the side marker"
            );
            for (which, at) in [("above", ABOVE), ("below", BELOW), ("side", SIDE)] {
                let color = color_at(&portrait, tall, at);
                assert!(is_marker(color), "9:16: the marker {which}: {color:?}");
            }
        },
    );
}

#[test]
fn combinations_that_do_not_work_answer_an_error_naming_them() {
    run(
        "refused",
        // The two HUD refusals hold in an app that has a HUD to draw.
        |app| {
            app.insert_resource(RenderOutHud::new(Arc::new(|_, _| {}), Arc::new(|_, _| {})));
        },
        |client, project| {
            for (extra, named) in [
                (
                    json!({ "bit_depth": 16, "format": "ffv1" }),
                    ["`bit_depth` 16", "movie formats"],
                ),
                (
                    json!({ "bit_depth": 16, "calibration": "applied" }),
                    ["`bit_depth` 16", "calibration"],
                ),
                (json!({ "bit_depth": 16, "hud": true }), ["`bit_depth` 16", "HUD"]),
                (
                    json!({ "format": "exr", "bit_depth": 16 }),
                    ["format \"exr\"", "`bit_depth` 16"],
                ),
                (
                    json!({ "format": "exr", "calibration": "applied" }),
                    ["format \"exr\"", "calibration"],
                ),
                (json!({ "format": "exr", "hud": true }), ["format \"exr\"", "UI"]),
                (
                    json!({ "aovs": ["depth"], "format": "ffv1" }),
                    ["`aovs`", "movie"],
                ),
                (
                    json!({ "aovs": ["depth"], "aov_format": "png" }),
                    ["aov_format \"png\"", "depth"],
                ),
                (
                    json!({ "time_map": [{ "frame": 0, "scale": 100 }] }),
                    ["`time_map`", "fixed steps"],
                ),
            ] {
                let mut params = json!({
                    "out": "renders/refused", "frames": 4, "fps": RATE, "width": 64, "height": 36,
                    "hud": false, "timeout_ms": CALL_TIMEOUT_MS,
                });
                params
                    .as_object_mut()
                    .expect("object")
                    .extend(extra.as_object().expect("object").clone());
                match client.call("render.out_start", params) {
                    Err(ClientError::Rpc(error)) => {
                        assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS, "{extra}");
                        for word in named {
                            assert!(
                                error.message.contains(word),
                                "{extra}: the error names {word}: {}",
                                error.message
                            );
                        }
                    }
                    other => panic!("{extra}: expected a refusal, got {other:?}"),
                }
            }
            assert!(
                !project.join("renders/refused").exists(),
                "a refused job creates nothing"
            );
        },
    );
}
