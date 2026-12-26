// SPDX-License-Identifier: MPL-2.0
//! Ambience in render-out (ADR-14742, `book/agents/render-out-audio.md`), on lavapipe with the
//! headless mixer (no output device). An ambience bed installed before the job and an
//! `.ambience.ron` played through `audio.ambience_play` are not carried into the job: they hold
//! through the arming and warm-up blocks and restart on delivered frame 0, every loop from its
//! first sample at its settled level and every file from its seed at clock 0. So the WAV does not
//! depend on `warmup_frames`, consecutive jobs with one request write the same samples, the job
//! holds one voice per bed layer, and the `audio` request has no policy key.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regia::audio::{
    AmbienceBed, Audio, AudioPlugin, AudioSettings, BedDrive, BedLayer, SoundAsset, SoundAssets, SoundClip,
};
use regia::prelude::*;
use regia_agent::client::{Client, ClientError};
use regia_agent::endpoint;
use regia_app::enable_fixed_step;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex,
    MeshRenderer, PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// A hang guard only: nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(900);
const CALL_TIMEOUT_MS: u64 = 60_000;
/// 40 frames at 30 fps, 48 kHz: 1600 sample frames a frame.
const FRAMES: usize = 40;
const PER_FRAME: usize = 1_600;
const RATE: u32 = 48_000;

/// A room tone and one call every 0.55 s at the listener: within 40 frames (1.33 s) the calls at
/// 0.55 s and 1.10 s fall due.
const GLADE: &str = r#"( version: 1, name: "glade", seed: 11,
    beds: [( name: "room", sound: Some("steady"), drive: Constant, curve: [(1.0, -12.0)] )],
    one_shots: [( name: "call", sounds: ["call"], interval_secs: (0.55, 0.55),
                  distance_m: (0.0, 0.0), volume_db: (-12.0, -12.0) )] )"#;

fn vertex(pos: [f32; 3], normal: [f32; 3]) -> LabVertex {
    LabVertex::from_pos_normal_uv(pos, normal, [0.0, 0.0])
}

fn triangle() -> Arc<CpuMesh> {
    Arc::new(CpuMesh {
        vertices: vec![
            vertex([-1.2, -0.9, 0.0], [-0.8, 0.0, 0.6]),
            vertex([1.2, -0.9, 0.0], [0.8, 0.0, 0.6]),
            vertex([0.0, 0.9, 0.0], [0.0, 0.0, 1.0]),
        ],
        indices: vec![0, 1, 2],
    })
}

fn settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.depth_prepass = false;
    settings
}

fn clip(samples: Vec<f32>) -> SoundAsset {
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("a valid clip"))
}

/// A one-second loop, loud for four frames from half a frame in, silent elsewhere: where it sits
/// in the WAV shows where the loop started.
fn marker() -> SoundAsset {
    let on = PER_FRAME / 2..PER_FRAME / 2 + 4 * PER_FRAME;
    clip(
        (0..RATE as usize)
            .map(|i| if on.contains(&i) { 0.5 } else { 0.0 })
            .collect(),
    )
}

/// Registers the generated sounds: the marker, a steady one-second loop and a 0.1 s call.
fn register(app: &mut App) {
    let mut sounds = SoundAssets::default();
    sounds.add("marker", marker());
    sounds.add("steady", clip(vec![0.5; RATE as usize]));
    sounds.add("call", clip(vec![0.5; RATE as usize / 10]));
    app.insert_resource(sounds);
}

/// The sounds and a bed of the marker and the steady loop, both at a constant level.
fn with_bed(app: &mut App) {
    register(app);
    app.insert_resource(AmbienceBed::with_layers(vec![
        BedLayer {
            sound: Some("marker".into()),
            ..BedLayer::new("marker", BedDrive::Constant, vec![(1.0, -6.0)])
        },
        BedLayer {
            sound: Some("steady".into()),
            ..BedLayer::new("steady", BedDrive::Constant, vec![(1.0, -12.0)])
        },
    ]));
}

/// What the host saw after an app frame.
#[derive(Clone, Copy, Debug)]
struct Seen {
    in_job: bool,
    voices: usize,
    /// `Audio::output_meter().frames`, read before the host rendered this frame's live block. It
    /// is the meter of the mixer that renders now: the job's own offline mixer while a job runs,
    /// else the output (`a_mixdown_does_not_count_into_the_output_meter` in regia_audio).
    meter_frames: u64,
}

fn call(client: &mut Client, method: &str, mut params: Value) -> Value {
    params["timeout_ms"] = json!(CALL_TIMEOUT_MS);
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

fn read_token(agent_dir: &Path) -> String {
    std::fs::read_to_string(agent_dir.join("token"))
        .expect("token file")
        .trim()
        .to_string()
}

/// Starts a job and polls `render.out_progress` until it ends.
fn render(client: &mut Client, params: Value) -> Value {
    let started = call(client, "render.out_start", params);
    assert!(
        started["audio"].is_object(),
        "the answer names the audio: {started}"
    );
    let job = started["job"].as_u64().expect("job id");
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while Instant::now() < deadline {
        let progress = call(client, "render.out_progress", json!({ "job": job }));
        if progress["status"] != json!("running") && progress["status"] != json!("cancelling") {
            return progress;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("render-out job {job} did not finish");
}

/// A job of [`FRAMES`] frames with `warmup` warm-up frames, a PCM16 WAV and two stems.
fn job(out: &Path, name: &str, warmup: u64) -> Value {
    json!({
        "out": out.join(name).display().to_string(), "name": name, "frames": FRAMES,
        "width": 32, "height": 24, "fps": 30, "hud": false, "warmup_frames": warmup,
        "audio": { "format": "pcm16", "stems": ["Ambience", "Music"] },
    })
}

/// The 16-bit samples of a PCM16 WAV (after its 44-byte header), interleaved stereo.
fn pcm16(path: &Path) -> Vec<i16> {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[36..40], b"data");
    bytes[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// A job's WAVs: the mix, the `Ambience` stem and the `Music` stem.
struct Take {
    mix: Vec<i16>,
    ambience: Vec<i16>,
    music: Vec<i16>,
}

/// Renders job `name` and reads its WAVs.
fn take(client: &mut Client, out: &Path, name: &str, warmup: u64) -> Take {
    let done = render(client, job(out, name, warmup));
    assert_eq!(done["status"], json!("done"), "{done}");
    let dir = out.join(name);
    Take {
        mix: pcm16(&dir.join(format!("{name}_audio.wav"))),
        ambience: pcm16(&dir.join(format!("{name}_audio_Ambience.wav"))),
        music: pcm16(&dir.join(format!("{name}_audio_Music.wav"))),
    }
}

/// A fresh headless app (renderer, headless mixer, agent) with a still triangle and `host`
/// applied; runs `script` against its agent with the output root and returns what the host saw
/// after every app frame, three frames after the script included. Outside a job the host pulls
/// one frame ([`PER_FRAME`] samples) from the headless output after each app frame, as a device
/// would, so the live output has a history before, between and after the jobs.
fn run(
    tag: &str,
    host: impl FnOnce(&mut App),
    script: impl FnOnce(&mut Client, &Path) + Send + 'static,
) -> Vec<Seen> {
    let project = regia_test_utils::unique_drive_project(&format!("render-out-ambience-{tag}"));
    let out = project.join("out");

    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        AudioPlugin,
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    });
    enable_fixed_step(&mut app, 60.0);
    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);
    app.insert_resource(settings());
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
    let material = Arc::new(CpuMaterial {
        base_color: [0.85, 0.42, 0.12, 1.0],
        roughness: 1.0,
        metallic: 0.0,
        ..CpuMaterial::default()
    });
    let mesh_tf = Transform::default();
    app.world_mut().spawn((
        mesh_tf,
        GlobalTransform(mesh_tf.compute_affine()),
        MeshRenderer::new(triangle(), material),
        DirectionalLight {
            direction: [0.0, 0.0, -1.0],
            color: [1.0, 1.0, 1.0],
            illuminance: 60_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
    host(&mut app);

    let ok = Arc::new(AtomicBool::new(false));
    let flag = ok.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let thread = std::thread::Builder::new()
        .name(format!("render-out-ambience-{tag}"))
        .spawn(move || {
            let deadline = Instant::now() + SCRIPT_TIMEOUT;
            let mut client = None;
            while Instant::now() < deadline {
                if let Ok((advertised, _)) = endpoint::read(&agent_dir)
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
            script(&mut client, &out);
            flag.store(true, Ordering::Relaxed);
        })
        .expect("spawn script");

    app.finish_plugins();
    let mut seen = Vec::new();
    let look = |app: &mut App, seen: &mut Vec<Seen>| {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        let in_job = audio.mixdown_active();
        seen.push(Seen {
            in_job,
            voices: audio.real_voice_count(),
            meter_frames: audio.output_meter().frames,
        });
        // During a job `render_offline` would render the job's mixer, so the host pulls nothing.
        if !in_job {
            audio
                .render_offline(PER_FRAME)
                .expect("the headless output renders");
        }
    };
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !ok.load(Ordering::Relaxed) && !thread.is_finished() && Instant::now() < deadline {
        app.update();
        look(&mut app, &mut seen);
    }
    thread.join().expect("script finished");
    for _ in 0..3 {
        app.update();
        look(&mut app, &mut seen);
    }
    let _ = std::fs::remove_dir_all(&project);
    seen
}

/// Samples of frame `index` (interleaved stereo).
fn frame(samples: &[i16], index: usize) -> &[i16] {
    &samples[index * PER_FRAME * 2..(index + 1) * PER_FRAME * 2]
}

#[test]
fn a_bed_installed_before_the_job_restarts_on_frame_zero_in_every_job() {
    let takes = Arc::new(Mutex::new(Vec::new()));
    let slot = takes.clone();
    let seen = run("bed", with_bed, move |client, out| {
        // Two consecutive jobs with one request, then one with a longer warm-up.
        for (name, warmup) in [("first", 2), ("second", 2), ("longer", 7)] {
            let t = take(client, out, name, warmup);
            slot.lock().expect("takes").push(t);
        }
    });
    let takes = takes.lock().expect("takes");
    let first = &takes[0];
    let length = 2 * FRAMES * PER_FRAME;
    for t in takes.iter() {
        assert_eq!(t.mix.len(), length, "the WAV is as long as the frames");
        assert_eq!(t.ambience.len(), length);
        assert_eq!(t.music.len(), length);
        assert!(t.music.iter().all(|s| *s == 0), "nothing plays on Music");
    }
    // Frame 0's first sample is the settled bed: no attack and no level carried in. The loops are
    // one second long, so frame 30 (where they wrap) holds frame 0's samples.
    let zero = frame(&first.ambience, 0);
    assert!(zero[0].unsigned_abs() > 1_000, "sample 0 is heard: {}", zero[0]);
    for (i, (a, b)) in zero.iter().zip(frame(&first.ambience, 30)).enumerate() {
        assert!(
            (i32::from(*a) - i32::from(*b)).abs() <= 2,
            "sample {i}: frame 0 {a} vs frame 30 {b}"
        );
    }
    // The marker loop started on frame 0's first sample: off for half a frame, then on.
    assert!(
        zero[..PER_FRAME]
            .iter()
            .all(|s| (i32::from(*s) - i32::from(zero[0])).abs() <= 2)
    );
    assert!(
        zero[PER_FRAME + 2].unsigned_abs() > zero[0].unsigned_abs() * 3 / 2,
        "the marker is on half a frame in: {} vs {}",
        zero[PER_FRAME + 2],
        zero[0]
    );
    for index in 0..FRAMES {
        assert!(
            frame(&first.mix, index).iter().any(|s| s.unsigned_abs() > 300),
            "frame {index} of the mix is heard"
        );
    }
    for t in &takes[1..] {
        assert!(
            t.mix == first.mix,
            "the same mix in every job, whatever the warm-up"
        );
        assert!(t.ambience == first.ambience, "the same stem in every job");
    }
    // The job holds the two bed loops and no more.
    let in_job: Vec<&Seen> = seen.iter().filter(|s| s.in_job).collect();
    assert!(!in_job.is_empty(), "the host saw the jobs");
    assert!(
        in_job.iter().all(|s| s.voices <= 2),
        "no duplicate voices: {in_job:?}"
    );
    assert!(in_job.iter().any(|s| s.voices == 2), "the bed plays in the job");
    // The output the job set aside renders nothing while it runs: outside the jobs its meter
    // counts exactly the host's pulls, and across every job (one or more frames in which the
    // meter is the job's own mixer's) it moves by the one pull before the job and no more.
    let live: Vec<(usize, &Seen)> = seen.iter().enumerate().filter(|(_, s)| !s.in_job).collect();
    let mut jobs = 0;
    for pair in live.windows(2) {
        let ((i, before), (j, after)) = (pair[0], pair[1]);
        jobs += usize::from(j > i + 1);
        assert_eq!(
            after.meter_frames,
            before.meter_frames + PER_FRAME as u64,
            "frames {i}..{j}: the output counts the host's pull and nothing from a job"
        );
    }
    assert!(jobs >= 1, "the output was seen before and after a job: {seen:?}");
    assert_eq!(
        seen.last().map(|s| s.voices),
        Some(2),
        "the live bed plays again after the jobs"
    );
}

#[test]
fn an_ambience_file_restarts_on_the_job_clock() {
    let listed = Arc::new(Mutex::new(None));
    let slot = listed.clone();
    let takes = Arc::new(Mutex::new(Vec::new()));
    let kept = takes.clone();
    run("file", register, move |client, out| {
        call(client, "audio.ambience_play", json!({ "text": GLADE }));
        kept.lock().expect("takes").push(take(client, out, "file", 3));
        *slot.lock().expect("list") = Some(call(client, "audio.ambience_list", json!({})));
        kept.lock().expect("takes").push(take(client, out, "again", 0));
    });
    let listed = listed.lock().expect("list").take().expect("listed");
    let glade = &listed["ambiences"][0];
    assert_eq!(glade["name"], "glade", "{listed}");
    let clock = glade["clock_secs"].as_f64().expect("clock");
    assert!(
        (clock - FRAMES as f64 / 30.0).abs() < 1e-3,
        "the file's clock is the job's ({clock} s after {FRAMES} frames)"
    );
    assert_eq!(
        glade["calls_played"], 2,
        "the calls at 0.55 s and 1.10 s: {glade}"
    );
    let takes = takes.lock().expect("takes");
    let zero = frame(&takes[0].ambience, 0);
    assert!(
        zero[0].unsigned_abs() > 1_000,
        "the room tone is heard from sample 0: {}",
        zero[0]
    );
    assert!(
        takes[0].ambience == takes[1].ambience,
        "the next job restarts it the same way"
    );
    assert!(takes[0].mix == takes[1].mix);
}

#[test]
fn the_audio_request_has_no_ambience_key() {
    let answer = Arc::new(Mutex::new(None));
    let slot = answer.clone();
    run("key", with_bed, move |client, out| {
        let mut params = job(out, "keyed", 0);
        params["audio"]["ambience"] = json!("carry");
        params["timeout_ms"] = json!(CALL_TIMEOUT_MS);
        *slot.lock().expect("answer") = Some(client.call("render.out_start", params));
    });
    let answer = answer.lock().expect("answer").take().expect("answered");
    match answer {
        Err(ClientError::Rpc(error)) => {
            assert!(
                error.message.contains("unknown `audio` key `ambience`"),
                "{}",
                error.message
            );
        }
        other => panic!("a policy key is refused: {other:?}"),
    }
}
