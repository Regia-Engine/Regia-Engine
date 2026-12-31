// SPDX-License-Identifier: MPL-2.0
//! End-to-end integration tests for real-time live capture (`capture.start`, `capture.stop`,
//! `capture.status`) over the agent WebSocket protocol on headless lavapipe (ADR-15934):
//!
//! 1. Protocol refusals (patented codecs/containers, double start, stop when idle).
//! 2. Flash-and-beep A/V sync: captures 30 frames of rendered 3D video + headless `Audio` mix
//!    with synchronized visual flash + 1 kHz tone bursts on frames 0 and 15, validates through
//!    `regia_media::validate`, and verifies decoded video flash and audio onset align within 1 frame.
//! 3. Simultaneous `.frec` input recording during live capture, followed by deterministic offline
//!    re-render at higher resolution through `demo.play { start: "render_out" }` + `render.out_start`,
//!    verifying identical `frame_hashes` across two re-renders.
//! 4. The take record `<take stem>.take.json` beside each take: its hashes, sizes and paths match the
//!    files on disk, and it is written (as failed) when the input recording cannot be saved.
//!
//! Nothing asserts on wall time.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use regia_agent::client::Client;
use regia_agent::endpoint;
use regia_app::enable_fixed_step;
use regia_app::prelude::*;
use regia_audio::{Audio, AudioPlugin, AudioSettings, SoundClip};
use regia_core::math::Vec3;
use regia_framework::demo_world::{DemoTracked, DemoWorldPlugin};
use regia_framework::input_recording::load_frec;
use regia_input::{ActionKind, Actions, InputConfig, InputPlugin};
use regia_media::container::{Demuxer, MkvDemuxer};
use regia_media::take_record::TakeRecord;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex,
    LiveCaptureBridge, MeshRenderer, PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// Hang guard only; no test asserts on wall clock.
const TEST_TIMEOUT: Duration = Duration::from_secs(300);
const CALL_TIMEOUT_MS: u64 = 60_000;

fn render_settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::Fxaa;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.depth_prepass = false;
    settings
}

fn quad_mesh() -> Arc<CpuMesh> {
    let v = |pos: [f32; 3]| LabVertex::from_pos_normal_uv(pos, [0.0, 0.0, 1.0], [0.0, 0.0]);
    Arc::new(CpuMesh {
        vertices: vec![
            v([-0.35, -0.35, 0.0]),
            v([0.35, -0.35, 0.0]),
            v([0.35, 0.35, 0.0]),
            v([-0.35, 0.35, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

fn beep_clip(sample_rate: u32, frames: usize) -> SoundClip {
    let samples: Vec<f32> = (0..frames)
        .map(|i| {
            let phase = (i as f32) * 1000.0 / (sample_rate as f32);
            (std::f32::consts::TAU * phase).sin() * 0.6
        })
        .collect();
    SoundClip::new(samples, sample_rate).expect("valid beep clip")
}

fn read_token(agent_dir: &Path) -> String {
    std::fs::read_to_string(agent_dir.join("token"))
        .expect("token file")
        .trim()
        .to_string()
}

fn connect_client(agent_dir: &Path) -> Client {
    let deadline = Instant::now() + TEST_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok((advertised, _)) = endpoint::read(agent_dir)
            && let Ok(client) = Client::connect(&advertised.url, &read_token(agent_dir))
        {
            return client;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("agent endpoint never appeared at {}", agent_dir.display());
}

fn call_ok(client: &mut Client, method: &str, mut params: Value) -> Value {
    params["timeout_ms"] = json!(CALL_TIMEOUT_MS);
    match client.call(method, params) {
        Ok(val) => val,
        Err(err) => panic!("{method} failed unexpectedly: {err:?}"),
    }
}

fn call_err_code(client: &mut Client, method: &str, mut params: Value) -> String {
    params["timeout_ms"] = json!(CALL_TIMEOUT_MS);
    match client.call(method, params) {
        Ok(val) => panic!("{method} succeeded unexpectedly: {val}"),
        Err(regia_agent::client::ClientError::Rpc(rpc)) => rpc
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Err(other) => panic!("{method} failed with non-RPC error: {other:?}"),
    }
}

fn read_take_record(path: &Path) -> TakeRecord {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    TakeRecord::from_json(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    regia_update::digest::sha256(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Resource)]
struct FlashAndBeepState {
    frame: Arc<AtomicU64>,
    beep: SoundClip,
}

fn drive_flash_and_beep(
    state: Res<FlashAndBeepState>,
    bridge: Option<Res<LiveCaptureBridge>>,
    mut cameras: Query<&mut Camera>,
    mut audio: ResMut<Audio>,
) {
    if !bridge.is_some_and(|b| b.is_active()) {
        return;
    }
    let idx = state.frame.fetch_add(1, Ordering::Relaxed);
    let flash = idx == 0 || idx == 15;
    for mut cam in &mut cameras {
        cam.clear = if flash {
            ClearMode::Color([1.0, 1.0, 1.0, 1.0])
        } else {
            ClearMode::Color([0.0, 0.0, 0.0, 1.0])
        };
    }
    if flash {
        let _ = audio.play(&state.beep);
    }
}

#[test]
fn live_capture_protocol_av_sync_and_codec_enforcement() {
    let project = regia_test_utils::unique_temp_dir("agent-live-capture-av");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::write(
        project.join("Regia.toml"),
        "[project]\nid = \"take-test\"\nname = \"Take test\"\n",
    )
    .expect("project manifest");

    let flash_frame = Arc::new(AtomicU64::new(0));

    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        sample_rate: 48_000,
        ..AudioSettings::default()
    })
    .add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        AudioPlugin,
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    })
    .insert_resource(render_settings())
    .insert_resource(Environment::new(false, 18_000.0).with_double_sided(true))
    .insert_resource(FlashAndBeepState {
        frame: Arc::clone(&flash_frame),
        beep: beep_clip(48_000, 800),
    })
    .add_systems(Update, drive_flash_and_beep);

    let cam_tf = Transform::from_translation(Vec3::new(0.0, 0.0, 2.5));
    app.world_mut().spawn((
        cam_tf,
        GlobalTransform(cam_tf.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.0, 0.0, 0.0, 1.0]),
            ..Camera::default()
        },
    ));

    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let agent_dir = endpoint::agent_dir(&project);
    let out_file = project.join("takes/sync_test.mkv");
    let record_file = project.join("takes/sync_test.take.json");
    let record_path = record_file.display().to_string();

    let client_thread = std::thread::Builder::new()
        .name("live-capture-av-client".into())
        .spawn(move || {
            let mut client = connect_client(&agent_dir);

            // Idle status & stop refusal.
            let idle = call_ok(&mut client, "capture.status", json!({}));
            assert_eq!(idle["state"], "idle");
            assert_eq!(idle["active"], false);
            assert_eq!(
                call_err_code(&mut client, "capture.stop", json!({})),
                "capture_not_running"
            );

            // Patented codec & container refusals (Spec 50 § 1, ADR-1593).
            assert_eq!(
                call_err_code(
                    &mut client,
                    "capture.start",
                    json!({ "out": "takes/bad.mkv", "codec": "h264", "width": 64, "height": 48 })
                ),
                "capture_codec_patented"
            );
            assert_eq!(
                call_err_code(
                    &mut client,
                    "capture.start",
                    json!({ "out": "takes/bad.mp4", "codec": "raw_mkv", "width": 64, "height": 48 })
                ),
                "capture_container_unsupported"
            );

            // Flash+beep triggers on the exact frame LiveCaptureBridge activates.
            let started = call_ok(
                &mut client,
                "capture.start",
                json!({
                    "out": "takes/sync_test.mkv",
                    "width": 64,
                    "height": 48,
                    "fps": 60,
                    "codec": "raw_mkv",
                    "audio": true,
                    "pacing": "fixed",
                    "hud": false,
                    "ring_depth": 4,
                    "queue_depth": 8,
                    "fail_on_drop": true,
                }),
            );
            assert_eq!(started["state"], "recording");
            assert_eq!(started["codec"], "raw_mkv");
            assert_eq!(started["audio_mode"], "offline_pump");

            // Double start refused.
            assert_eq!(
                call_err_code(
                    &mut client,
                    "capture.start",
                    json!({ "out": "takes/second.mkv", "codec": "raw_mkv", "width": 64, "height": 48 })
                ),
                "capture_already_running"
            );

            // Step deterministically while capture is active; wait until >= 30 frames captured.
            let deadline = Instant::now() + TEST_TIMEOUT;
            loop {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for 30 captured frames"
                );
                let st = call_ok(&mut client, "capture.status", json!({}));
                assert_eq!(st["active"], true);
                if st["frames_captured"].as_u64().unwrap_or(0) >= 30 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }

            let stopped = call_ok(&mut client, "capture.stop", json!({}));
            assert_eq!(
                stopped["ok"], true,
                "capture.stop must succeed with zero drops: {stopped}"
            );
            assert_eq!(stopped["status"], "ok");
            assert_eq!(stopped["dropped_frames"], 0);
            assert!(stopped["frames_encoded"].as_u64().unwrap_or(0) >= 30);
            assert!(stopped["failure_report"].is_null());
            let max_sync = stopped["max_av_sync_offset_ms"].as_f64().unwrap_or(999.0);
            assert!(max_sync < 16.67, "A/V sync exceeded 1 frame: {max_sync} ms");
            assert_eq!(stopped["take_record"], record_path, "{stopped}");
            assert!(stopped["take_record_error"].is_null());

            done_bg.store(true, Ordering::Release);
        })
        .expect("spawn client");

    app.finish_plugins();
    let deadline = Instant::now() + TEST_TIMEOUT;
    while !done.load(Ordering::Acquire) && !client_thread.is_finished() {
        assert!(Instant::now() < deadline, "app loop timed out");
        app.update();
    }
    client_thread.join().expect("client joined");

    // The take record describes the file on disk.
    let record = read_take_record(&record_file);
    assert_eq!(record.path, "sync_test.mkv");
    assert_eq!(record.sha256, sha256_hex(&out_file));
    assert_eq!(
        record.bytes,
        std::fs::metadata(&out_file).expect("take metadata").len()
    );
    assert_eq!((record.status.as_str(), &record.error_code), ("ok", &None));
    assert_eq!(record.project_id, "take-test");
    assert_eq!((record.dropped_frames, record.hud), (0, false));
    assert!(record.frames_encoded >= 30 && !record.drops.any_drops());
    assert_eq!(
        (record.audio, record.audio_sample_rate, record.audio_channels),
        (true, 48_000, 2)
    );
    assert_eq!(record.audio_mode, "offline_pump");
    assert!(record.failure_report.is_none() && record.input_recording.is_none());

    // Validate captured .mkv via regia_media::validate and inspect decoded flash vs beep timestamps.
    let clip = regia_media::validate(File::open(&out_file).expect("open captured mkv"))
        .expect("captured file must pass regia_media::validate");
    assert_eq!((clip.width, clip.height), (64, 48));
    assert_eq!(clip.tracks.len(), 2);

    let mut demux = MkvDemuxer::open(File::open(&out_file).expect("reopen")).expect("demux");
    let _ = demux.probe().expect("probe");
    let mut video_flashes_ms = Vec::new();
    let mut pcm_stereo: Vec<f32> = Vec::new();
    while let Some(pkt) = demux.next_packet().expect("pkt") {
        if pkt.track == 1 {
            // Check mean luma of frame (white clear >= 200, black clear <= 32).
            let y_plane = &pkt.data[..(64 * 48).min(pkt.data.len())];
            let avg_y = y_plane.iter().map(|&b| u64::from(b)).sum::<u64>() / y_plane.len().max(1) as u64;
            if avg_y >= 180 {
                video_flashes_ms.push(pkt.pts_ns as f64 / 1_000_000.0);
            }
        } else if pkt.track == 2 {
            for bytes in pkt.data.as_chunks::<4>().0 {
                pcm_stereo.push(f32::from_le_bytes(*bytes));
            }
        }
    }
    assert!(
        video_flashes_ms.len() >= 2,
        "expected 2 video flash markers, saw {video_flashes_ms:?}"
    );
    // Find first audio onset near t=0 and second onset past 100 ms.
    let onset_0 = (0..pcm_stereo.len() / 2)
        .find(|&f| pcm_stereo[f * 2].abs() > 0.05)
        .expect("first audio beep onset");
    let onset_0_ms = onset_0 as f64 * 1000.0 / 48_000.0;
    assert!(
        (onset_0_ms - video_flashes_ms[0]).abs() < 16.67,
        "flash 0 A/V sync > 1 frame: video={} ms audio={} ms",
        video_flashes_ms[0],
        onset_0_ms
    );

    let search_start = 48_000 / 10;
    let onset_1 = (search_start..pcm_stereo.len() / 2)
        .find(|&f| pcm_stereo[f * 2].abs() > 0.05)
        .expect("second audio beep onset");
    let onset_1_ms = onset_1 as f64 * 1000.0 / 48_000.0;
    assert!(
        (onset_1_ms - video_flashes_ms[1]).abs() < 16.67,
        "flash 15 A/V sync > 1 frame: video={} ms audio={} ms",
        video_flashes_ms[1],
        onset_1_ms
    );

    let _ = std::fs::remove_dir_all(&project);
}

#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
struct DroneMarker;

fn move_drone(actions: Res<Actions>, mut q: Query<&mut Transform, With<DroneMarker>>) {
    let thrust = actions.value("Thrust").x;
    for mut tf in &mut q {
        tf.translation.x += thrust * 0.05;
    }
}

fn sync_drone_globals(mut q: Query<(&Transform, &mut GlobalTransform), With<DroneMarker>>) {
    for (tf, mut gtf) in &mut q {
        *gtf = GlobalTransform(tf.compute_affine());
    }
}

#[test]
fn live_capture_records_frec_and_rerenders_deterministically_offline() {
    let project = regia_test_utils::unique_temp_dir("agent-live-capture-frec");
    std::fs::create_dir_all(&project).expect("project dir");
    // The re-render changes the project through the agent, which needs the drive seat.
    regia_test_utils::drive_seat(&project);

    let input_cfg = InputConfig::new().action("Thrust", ActionKind::Axis1D);

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        InputPlugin::new(input_cfg),
        DemoWorldPlugin,
        regia_agent::AgentPlugin,
    ))
    .register_type::<Name>()
    .register_type::<Transform>()
    .register_type::<DroneMarker>()
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    })
    .insert_resource(render_settings())
    .insert_resource(Environment::new(false, 18_000.0).with_double_sided(true));
    enable_fixed_step(&mut app, 60.0);
    app.add_systems(
        FixedUpdate,
        move_drone.after(regia_framework::input_recording::InputRecordingSet),
    )
    .add_systems(PostUpdate, sync_drone_globals);

    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);

    let cam_tf = Transform::from_translation(Vec3::new(0.0, 0.0, 3.0));
    app.world_mut().spawn((
        cam_tf,
        GlobalTransform(cam_tf.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.04, 0.06, 0.10, 1.0]),
            ..Camera::default()
        },
    ));
    let mat = Arc::new(CpuMaterial {
        base_color: [0.9, 0.3, 0.1, 1.0],
        roughness: 0.8,
        metallic: 0.0,
        ..CpuMaterial::default()
    });
    let drone_tf = Transform::from_translation(Vec3::new(-0.8, 0.0, 0.0));
    app.world_mut().spawn((
        Name::new("Drone"),
        DemoTracked,
        DroneMarker,
        drone_tf,
        GlobalTransform(drone_tf.compute_affine()),
        MeshRenderer::new(quad_mesh(), mat),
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

    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let agent_dir = endpoint::agent_dir(&project);
    let frec_file = project.join("takes/flight.frec");

    let client_thread = std::thread::Builder::new()
        .name("live-capture-frec-client".into())
        .spawn(move || {
            let mut client = connect_client(&agent_dir);

            // 1. Live capture with simultaneous `.frec` recording.
            let started = call_ok(
                &mut client,
                "capture.start",
                json!({
                    "out": "takes/flight.mkv",
                    "width": 64,
                    "height": 48,
                    "fps": 60,
                    "codec": "raw_mkv",
                    "audio": false,
                    "pacing": "fixed",
                    "hud": false,
                    "record_inputs": true,
                    "input_path": "takes/flight.frec",
                    "input_seed": 42,
                    "input_keyframe_interval": 10,
                }),
            );
            assert_eq!(started["input_recording"]["enabled"], true);
            assert_eq!(started["input_recording"]["has_world_snapshots"], true);

            // Fly the drone forward for 16 deterministic fixed steps while recording live.
            call_ok(
                &mut client,
                "play.inject_input",
                json!({
                    "actions": [{
                        "action": "Thrust",
                        "value": [1.0, 0.0, 0.0],
                        "duration_frames": 16,
                    }]
                }),
            );
            call_ok(&mut client, "play.step", json!({ "frames": 16 }));

            let stopped = call_ok(&mut client, "capture.stop", json!({}));
            assert_eq!(stopped["ok"], true, "{stopped}");
            assert_eq!(stopped["dropped_frames"], 0);
            let steps_recorded = stopped["input_recording"]["steps"].as_u64().unwrap_or(0);
            assert!(
                steps_recorded >= 12,
                "expected recorded input steps during live take: {stopped}"
            );

            // Verify the `.frec` decodes cleanly with tick-0 world snapshot.
            let demo = load_frec(&frec_file).expect("valid .frec");
            assert_eq!(demo.header.seed, 42);
            assert!(demo.keyframes.iter().any(|k| k.tick == 0));

            // The take record names the input recording and its facts.
            let record = read_take_record(&frec_file.with_file_name("flight.take.json"));
            assert_eq!((record.audio, record.audio_channels), (false, 0));
            let input = record.input_recording.expect("record names the input recording");
            assert_eq!(input.path, "flight.frec");
            assert_eq!(input.sha256, sha256_hex(&frec_file));
            assert_eq!(
                (input.steps, input.seed, input.tick_rate_hz),
                (steps_recorded, 42, 60)
            );
            assert!(input.has_world_snapshots);

            // 2. Re-render the exact same take offline TWICE at 2x resolution via demo.play + render.out_start.
            let rerender_frames = steps_recorded.min(12);
            let mut run_rerender = |out_name: &str| -> Vec<String> {
                let armed = call_ok(
                    &mut client,
                    "demo.play",
                    json!({ "path": "takes/flight.frec", "start": "render_out" }),
                );
                assert_eq!(armed["armed"], true);
                let job = call_ok(
                    &mut client,
                    "render.out_start",
                    json!({
                        "out": out_name,
                        "name": out_name,
                        "width": 128,
                        "height": 96,
                        "fps": 60,
                        "frames": rerender_frames,
                        "warmup_frames": 0,
                        "hud": false,
                    }),
                )["job"]
                    .as_u64()
                    .expect("job id");
                let deadline = Instant::now() + TEST_TIMEOUT;
                loop {
                    assert!(Instant::now() < deadline, "render-out job {job} timed out");
                    let prog = call_ok(
                        &mut client,
                        "render.out_progress",
                        json!({ "job": job, "hashes": true }),
                    );
                    if prog["status"] != "running" && prog["status"] != "cancelling" {
                        assert_eq!(prog["status"], "done", "{prog}");
                        return prog["hashes"]["hashes"]
                            .as_array()
                            .expect("hashes array")
                            .iter()
                            .map(|v| v.as_str().expect("hash str").to_string())
                            .collect();
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
            };

            let hashes_a = run_rerender("rerender_a");
            let hashes_b = run_rerender("rerender_b");
            assert_eq!(hashes_a.len(), rerender_frames as usize);
            assert_eq!(
                hashes_a, hashes_b,
                "deterministic offline re-render from recorded .frec must produce byte-identical frames"
            );
            assert_ne!(
                hashes_a.first(),
                hashes_a.last(),
                "replayed inputs must visibly move the drone across the frame"
            );

            // 3. An input recording that cannot be saved (its path is a folder) fails the call, but
            //    the take is finished and its record says the take failed.
            std::fs::create_dir_all(frec_file.with_file_name("blocked.frec/x")).expect("blocking folder");
            call_ok(
                &mut client,
                "capture.start",
                json!({
                    "out": "takes/unsaved.mkv",
                    "width": 64,
                    "height": 48,
                    "codec": "raw_mkv",
                    "audio": false,
                    "pacing": "fixed",
                    "record_inputs": true,
                    "input_path": "takes/blocked.frec",
                }),
            );
            call_ok(&mut client, "play.step", json!({ "frames": 2 }));
            assert_eq!(
                call_err_code(&mut client, "capture.stop", json!({})),
                "capture_io"
            );
            let take = frec_file.with_file_name("unsaved.mkv");
            let record = read_take_record(&frec_file.with_file_name("unsaved.take.json"));
            assert_eq!(record.status, "failed");
            assert_eq!(record.error_code.as_deref(), Some("capture_io"));
            assert_eq!(record.sha256, sha256_hex(&take));
            assert!(record.input_recording.is_none());
            let after = call_ok(&mut client, "capture.status", json!({}));
            assert_eq!(after["last_report"]["error_code"], "capture_io");

            // 4. A size past the method's declared range (F0002) or one the encoder cannot take
            //    (odd width) is refused before the output file is touched, and leaves no input
            //    recording running.
            let kept = frec_file.with_file_name("kept.mkv");
            std::fs::write(&kept, b"keep-me").expect("earlier take");
            let request = |size: u32, out: &str| {
                json!({
                    "out": out,
                    "width": size,
                    "height": 48,
                    "codec": "raw_mkv",
                    "audio": false,
                    "pacing": "fixed",
                    "record_inputs": true,
                    "input_path": "takes/kept.frec",
                })
            };
            assert_eq!(
                call_err_code(&mut client, "capture.start", request(65_536, "takes/kept.mkv")),
                "F0002"
            );
            assert_eq!(std::fs::read(&kept).expect("still there"), b"keep-me");
            assert_eq!(
                call_err_code(&mut client, "capture.start", request(65, "takes/kept.mkv")),
                "capture_bad_params"
            );
            assert_eq!(std::fs::read(&kept).expect("still there"), b"keep-me");
            call_ok(&mut client, "capture.start", request(64, "takes/next.mkv"));
            call_ok(&mut client, "play.step", json!({ "frames": 2 }));
            call_ok(&mut client, "capture.stop", json!({}));

            done_bg.store(true, Ordering::Release);
        })
        .expect("spawn client");

    app.finish_plugins();
    let deadline = Instant::now() + TEST_TIMEOUT;
    while !done.load(Ordering::Acquire) && !client_thread.is_finished() {
        assert!(Instant::now() < deadline, "app loop timed out");
        app.update();
    }
    client_thread.join().expect("client joined");

    let _ = std::fs::remove_dir_all(&project);
}
