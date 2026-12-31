// SPDX-License-Identifier: MPL-2.0
//! Real-time live-capture soak & GPU benchmark harness (ADR-15934).
//!
//! Runs a continuous 3D scene (animated camera, lit mesh field, periodic flash+beep A/V sync
//! markers, real `Audio` offline/live mixer) through `RenderPlugin`, `LiveCaptureBridge`, and
//! `LiveCaptureSession`, optionally measuring a capture-OFF baseline before recording so the exact
//! per-frame capture cost can be reported on both farm GPUs and lavapipe.
//!
//! Usage:
//! `cargo run --release -p regia_agent --example live_capture_soak -- \`
//! `  --width 3840 --height 2160 --seconds 60 --fps 60 --codec av1_nvenc --out /tmp/take4k.webm`

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia_agent::client::Client;
use regia_agent::endpoint;
use regia_app::prelude::*;
use regia_audio::{Audio, AudioPlugin, AudioSettings, SoundClip};
use regia_core::math::{Mat3, Quat, Vec3};
use regia_render::runtime::RuntimeRenderer;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, ExtractedFrame,
    LabVertex, LiveCaptureBridge, MeshRenderer, PostSettings, RenderDevice, RenderPlugin,
    RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

struct Args {
    width: u32,
    height: u32,
    seconds: u64,
    fps: u32,
    codec: String,
    out: PathBuf,
    pacing: String,
    ring_depth: u32,
    queue_depth: u32,
    gpu_i420: bool,
    baseline_frames: u64,
    audio: bool,
    flash_every_frames: u64,
}

fn parse_args() -> Args {
    let mut args = Args {
        width: 2560,
        height: 1440,
        seconds: 60,
        fps: 60,
        codec: "auto".into(),
        out: PathBuf::from("live_capture_soak.mkv"),
        pacing: "realtime".into(),
        ring_depth: 6,
        queue_depth: 32,
        gpu_i420: true,
        baseline_frames: 60,
        audio: true,
        flash_every_frames: 300,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let val = it.next().unwrap_or_default();
        match flag.as_str() {
            "--width" => args.width = val.parse().expect("--width"),
            "--height" => args.height = val.parse().expect("--height"),
            "--seconds" => args.seconds = val.parse().expect("--seconds"),
            "--fps" => args.fps = val.parse().expect("--fps"),
            "--codec" => args.codec = val,
            "--out" => args.out = PathBuf::from(val),
            "--pacing" => args.pacing = val,
            "--ring-depth" => args.ring_depth = val.parse().expect("--ring-depth"),
            "--queue-depth" => args.queue_depth = val.parse().expect("--queue-depth"),
            "--gpu-i420" => args.gpu_i420 = val.parse().expect("--gpu-i420"),
            "--baseline-frames" => args.baseline_frames = val.parse().expect("--baseline-frames"),
            "--audio" => args.audio = val.parse().expect("--audio"),
            "--flash-every" => args.flash_every_frames = val.parse().expect("--flash-every"),
            other => panic!("unknown flag: {other}"),
        }
    }
    args
}

fn cube_mesh() -> Arc<CpuMesh> {
    let p = [
        [-0.5, -0.5, 0.5],
        [0.5, -0.5, 0.5],
        [0.5, 0.5, 0.5],
        [-0.5, 0.5, 0.5],
        [-0.5, -0.5, -0.5],
        [0.5, -0.5, -0.5],
        [0.5, 0.5, -0.5],
        [-0.5, 0.5, -0.5],
    ];
    let faces: &[([usize; 4], [f32; 3])] = &[
        ([0, 1, 2, 3], [0.0, 0.0, 1.0]),
        ([5, 4, 7, 6], [0.0, 0.0, -1.0]),
        ([4, 0, 3, 7], [-1.0, 0.0, 0.0]),
        ([1, 5, 6, 2], [1.0, 0.0, 0.0]),
        ([3, 2, 6, 7], [0.0, 1.0, 0.0]),
        ([4, 5, 1, 0], [0.0, -1.0, 0.0]),
    ];
    let mut vertices = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    for (quad, n) in faces {
        let base = vertices.len() as u32;
        for (k, &idx) in quad.iter().enumerate() {
            let uv = match k {
                0 => [0.0, 0.0],
                1 => [1.0, 0.0],
                2 => [1.0, 1.0],
                _ => [0.0, 1.0],
            };
            vertices.push(LabVertex::from_pos_normal_uv(p[idx], *n, uv));
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    Arc::new(CpuMesh { vertices, indices })
}

fn sync_beep(sample_rate: u32, frames: usize) -> SoundClip {
    let samples: Vec<f32> = (0..frames)
        .map(|i| {
            let phase = (i as f32) * 1000.0 / (sample_rate as f32);
            (std::f32::consts::TAU * phase).sin() * 0.5
        })
        .collect();
    SoundClip::new(samples, sample_rate).expect("valid beep clip")
}

#[derive(Resource)]
struct SoakScene {
    frame: u64,
    capture_frame: u64,
    flash_every: u64,
    beep: SoundClip,
    audio_enabled: bool,
}

fn look_at_transform(eye: Vec3, target: Vec3, up: Vec3) -> Transform {
    let forward = (target - eye).normalize_or_zero();
    let right = forward.cross(up).normalize_or_zero();
    let true_up = right.cross(forward);
    let rot = Quat::from_mat3(&Mat3::from_cols(right, true_up, -forward));
    Transform {
        translation: eye,
        rotation: rot,
        scale: Vec3::ONE,
    }
}

fn animate_scene(
    mut state: ResMut<SoakScene>,
    bridge: Option<Res<LiveCaptureBridge>>,
    mut cameras: Query<(&mut Transform, &mut GlobalTransform, &mut Camera)>,
    audio: Option<ResMut<Audio>>,
) {
    state.frame += 1;
    let angle = state.frame as f32 * 0.015;
    let capturing = bridge.is_some_and(|b| b.is_active());
    let flash = capturing && state.flash_every > 0 && state.capture_frame.is_multiple_of(state.flash_every);
    if capturing {
        state.capture_frame += 1;
    }
    for (mut tf, mut gtf, mut cam) in &mut cameras {
        let pos = Vec3::new(
            angle.sin() * 8.0,
            3.0 + (angle * 0.5).sin() * 1.2,
            angle.cos() * 8.0,
        );
        *tf = look_at_transform(pos, Vec3::ZERO, Vec3::Y);
        *gtf = GlobalTransform(tf.compute_affine());
        cam.clear = if flash {
            ClearMode::Color([1.0, 1.0, 1.0, 1.0])
        } else {
            ClearMode::Color([0.08, 0.14, 0.24, 1.0])
        };
    }
    if flash
        && state.audio_enabled
        && let Some(mut audio) = audio
    {
        let _ = audio.play(&state.beep);
    }
}

fn pace_until(deadline: Instant) {
    let now = Instant::now();
    if now >= deadline {
        return;
    }
    let rem = deadline - now;
    if rem > Duration::from_millis(2) {
        std::thread::sleep(rem - Duration::from_millis(1));
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

fn main() {
    let args = parse_args();
    let temp_project = regia_test_utils::unique_temp_dir("live-capture-soak");
    std::fs::create_dir_all(&temp_project).expect("project dir");
    let (project, out_path, cleanup_project) = if args.out.is_absolute() {
        let parent = args
            .out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .expect("absolute --out must have a parent directory")
            .to_path_buf();
        std::fs::create_dir_all(&parent).expect("create out parent");
        (parent, args.out.clone(), false)
    } else {
        let out = temp_project.join(&args.out);
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).expect("create out parent");
        }
        (temp_project.clone(), out, true)
    };

    let mut render_settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    render_settings.post = PostSettings::golden_deterministic();
    render_settings.profile.anti_aliasing = AntiAliasing::Fxaa;
    render_settings.profile.auto_exposure = false;
    render_settings.profile.bloom = false;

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
    .insert_resource(render_settings)
    .insert_resource(Environment::new(false, 18_000.0).with_double_sided(true))
    .insert_resource(SoakScene {
        frame: 0,
        capture_frame: 0,
        flash_every: args.flash_every_frames,
        beep: sync_beep(48_000, 1200),
        audio_enabled: args.audio,
    })
    .add_systems(Update, animate_scene);

    // Build an animated 3D grid of lit cubes so GPU rendering does realistic work.
    let cam_tf = look_at_transform(Vec3::new(0.0, 3.0, 8.0), Vec3::ZERO, Vec3::Y);
    app.world_mut().spawn((
        cam_tf,
        GlobalTransform(cam_tf.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.08, 0.14, 0.24, 1.0]),
            ..Camera::default()
        },
    ));
    let cube = cube_mesh();
    for gx in -3..=3 {
        for gz in -3..=3 {
            let mat = Arc::new(CpuMaterial {
                base_color: [
                    0.2 + ((gx + 3) as f32) * 0.11,
                    0.35 + ((gz + 3) as f32) * 0.08,
                    0.65 - ((gx + 3) as f32) * 0.06,
                    1.0,
                ],
                roughness: 0.45,
                metallic: 0.1,
                ..CpuMaterial::default()
            });
            let tf = Transform {
                translation: Vec3::new(gx as f32 * 1.4, 0.0, gz as f32 * 1.4),
                rotation: Quat::from_rotation_y((gx + gz) as f32 * 0.2),
                scale: Vec3::splat(0.75),
            };
            app.world_mut().spawn((
                tf,
                GlobalTransform(tf.compute_affine()),
                MeshRenderer::new(Arc::clone(&cube), mat),
            ));
        }
    }
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        DirectionalLight {
            direction: [-0.4, -0.8, -0.4],
            color: [1.0, 0.96, 0.9],
            illuminance: 80_000.0,
            cast_shadows: true,
            static_shadow: false,
        },
    ));

    app.finish_plugins();
    if !app.world().contains_resource::<RenderDevice>() {
        let device = RenderDevice::headless().expect("headless GPU device");
        app.insert_resource(device);
    }

    let (adapter_name, adapter_backend, driver_info) =
        app.world().get_resource::<RenderDevice>().map_or_else(
            || ("unknown".into(), "unknown".into(), String::new()),
            |d| {
                let info = d.adapter.get_info();
                (info.name, format!("{:?}", info.backend), info.driver_info)
            },
        );

    // Warm up renderer + shaders at target resolution.
    for _ in 0..5 {
        app.update();
        let device = app.world().resource::<RenderDevice>().clone();
        app.world_mut()
            .resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
                let extracted = world.resource::<ExtractedFrame>();
                let _ = runtime.render_window_views_offscreen(
                    &device,
                    extracted,
                    (args.width, args.height),
                    None,
                );
            });
    }

    // Measure capture-OFF baseline rendering frame time at target resolution (same 3D scene +
    // offscreen render, without readback ring or encoder).
    let mut baseline_ms_total = 0.0f64;
    let mut baseline_ms_max = 0.0f64;
    for _ in 0..args.baseline_frames {
        let t0 = Instant::now();
        app.update();
        let device = app.world().resource::<RenderDevice>().clone();
        app.world_mut()
            .resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
                let extracted = world.resource::<ExtractedFrame>();
                let _ = runtime.render_window_views_offscreen(
                    &device,
                    extracted,
                    (args.width, args.height),
                    None,
                );
            });
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        baseline_ms_total += dt;
        baseline_ms_max = baseline_ms_max.max(dt);
    }
    let baseline_ms_avg = if args.baseline_frames > 0 {
        baseline_ms_total / args.baseline_frames as f64
    } else {
        0.0
    };

    // Connect over the real agent protocol to start, monitor, and stop capture.
    let agent_dir = endpoint::agent_dir(&project);
    let token = std::fs::read_to_string(agent_dir.join("token"))
        .expect("token")
        .trim()
        .to_string();
    let (advertised, _) = endpoint::read(&agent_dir).expect("endpoint");

    let start_done = Arc::new(AtomicBool::new(false));
    let stop_req = Arc::new(AtomicBool::new(false));
    let stop_report = Arc::new(std::sync::Mutex::new(None::<Value>));

    let start_done_bg = Arc::clone(&start_done);
    let stop_req_bg = Arc::clone(&stop_req);
    let stop_report_bg = Arc::clone(&stop_report);

    let width = args.width;
    let height = args.height;
    let fps = args.fps;
    let codec = args.codec.clone();
    let pacing = args.pacing.clone();
    let ring_depth = args.ring_depth;
    let queue_depth = args.queue_depth;
    let gpu_i420 = args.gpu_i420;
    let audio_flag = args.audio;
    let out_str = out_path.display().to_string();

    let client_handle = std::thread::Builder::new()
        .name("soak-agent-client".into())
        .spawn(move || {
            let mut client = Client::connect(&advertised.url, &token).expect("connect");
            let started = client
                .call(
                    "capture.start",
                    json!({
                        "out": out_str,
                        "width": width,
                        "height": height,
                        "fps": fps,
                        "codec": codec,
                        "audio": audio_flag,
                        "pacing": pacing,
                        "ring_depth": ring_depth,
                        "queue_depth": queue_depth,
                        "gpu_i420": gpu_i420,
                        "hud": false,
                        "fail_on_drop": true,
                        "timeout_ms": 60_000,
                    }),
                )
                .expect("capture.start");
            assert_eq!(started["state"], "recording", "{started}");
            start_done_bg.store(true, Ordering::Release);

            while !stop_req_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let report = client
                .call("capture.stop", json!({ "timeout_ms": 120_000 }))
                .expect("capture.stop");
            *stop_report_bg.lock().expect("lock") = Some(report);
        })
        .expect("spawn client");

    // Pump until capture.start has been dispatched on the main thread (or the client thread exits).
    while !start_done.load(Ordering::Acquire) {
        if client_handle.is_finished() {
            client_handle.join().expect("client thread panicked during start");
            std::process::exit(1);
        }
        app.update();
    }

    let captured_during_start = app.world().resource::<SoakScene>().capture_frame;
    let target_frames = (args.seconds * u64::from(args.fps)).saturating_sub(captured_during_start);
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(args.fps.max(1)));
    let capture_wall_start = Instant::now();
    let mut frame_work_ms_total = 0.0f64;
    let mut frame_work_ms_max = 0.0f64;

    for i in 0..target_frames {
        let frame_t0 = Instant::now();
        app.update();
        let work_ms = frame_t0.elapsed().as_secs_f64() * 1000.0;
        frame_work_ms_total += work_ms;
        frame_work_ms_max = frame_work_ms_max.max(work_ms);
        if args.pacing == "realtime" {
            let next_deadline = capture_wall_start + frame_period * (i as u32 + 1);
            pace_until(next_deadline);
        }
    }
    let capture_wall_secs = capture_wall_start.elapsed().as_secs_f64();

    stop_req.store(true, Ordering::Release);
    while stop_report.lock().expect("lock").is_none() {
        if client_handle.is_finished() {
            break;
        }
        app.update();
        std::thread::sleep(Duration::from_millis(2));
    }
    client_handle.join().expect("client join");

    let report = stop_report.lock().expect("lock").take().expect("report");
    let frame_work_ms_avg = frame_work_ms_total / target_frames.max(1) as f64;

    let summary = json!({
        "adapter_name": adapter_name,
        "adapter_backend": adapter_backend,
        "driver_info": driver_info,
        "width": args.width,
        "height": args.height,
        "fps": args.fps,
        "seconds_target": args.seconds,
        "wall_secs": capture_wall_secs,
        "baseline_render_ms_avg": baseline_ms_avg,
        "baseline_render_ms_max": baseline_ms_max,
        "capture_frame_ms_avg": frame_work_ms_avg,
        "capture_frame_ms_max": frame_work_ms_max,
        "capture_overhead_delta_ms": frame_work_ms_avg - baseline_ms_avg,
        "report": report,
    });
    println!("{}", serde_json::to_string_pretty(&summary).expect("json"));

    if cleanup_project {
        let _ = std::fs::remove_dir_all(&temp_project);
    } else {
        let _ = std::fs::remove_dir_all(&temp_project);
        let _ = std::fs::remove_dir_all(endpoint::agent_dir(&project));
    }
    if report["ok"] != true {
        std::process::exit(1);
    }
}
