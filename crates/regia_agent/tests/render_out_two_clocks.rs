// SPDX-License-Identifier: MPL-2.0
//! Which clock each system runs on under a `time_map` (ADR-1524), on lavapipe: one test per row
//! of the system table in `book/agents/render-out.md`, section "Two clocks".
//!
//! Every test renders a job at half speed, so one frame is 40 ms on the render clock and 20 ms on
//! the simulation clock, and measures how far the row's own clock moves per frame. The expected
//! clock comes from the page ([`documented`]), so a wrong table fails here as well as a changed
//! engine. [`the_page_and_the_tests_name_the_same_rows`] holds the two lists together.
//!
//! Nothing asserts on wall time.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use regia::audio::{Audio, AudioPlugin, AudioSettings, PlaybackParams, SoundAsset, SoundClip};
use regia::prelude::*;
use regia_agent::client::Client;
use regia_agent::endpoint;
use regia_animation::clip::{JointTrack, PropertyTrack, TrackCurve};
use regia_animation::components::{Animator, spawn_skeleton};
use regia_animation::crowd::{CrowdAnimation, CrowdAnimationPlugin};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_animation::{AnimationClip, AnimationPlugin, PropertyAnimator};
use regia_app::{FixedTime, enable_fixed_step};
use regia_core::math::{Quat, Vec3};
use regia_framework::cloth::{ClothGluePlugin, ClothOutput, ClothSim};
use regia_framework::net_replay::{
    NetReplayPlayer, NetReplayPlugin, ReplayOptions, open_replay, replay_state,
};
use regia_framework::replay_sim::{ReplayHeader, ReplaySim, SyntheticReplay};
use regia_framework::shots::{ShotPlayer, ShotSequence};
use regia_framework::spectator::SpectatorPlugin;
use regia_net::model::NetMode;
use regia_net::plugin::NetPlugin;
use regia_net::recorder::{RecorderConfig, start_recording, stop_recording};
use regia_net::replication::Replicated;
use regia_net::settings::{NetSettings, StateChannel};
use regia_net::testing::LoopbackHub;
use regia_physics::cloth::asset::SimMeshInput;
use regia_physics::cloth::{ClothAsset, ClothSource};
use regia_physics::{Collider, PhysicsPlugin, PhysicsPose, RigidBody, Velocity};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex,
    MeshRenderer, PostSettings, RenderDevice, RenderPlugin, RenderProfilePreset, RenderSettings,
    RuntimeRenderer,
};
use regia_scene::{GlobalTransform, Transform};
use regia_terrain::{
    SwashConfig, SwashSettings, SwashWetnessMask, WaterBody, WaterClock, WaterLook, WaterPlugin,
};
use regia_ui::{
    NodeStyle, Style, SubtitleQueue, Tween, TweenProperty, TweenValue, UiPlugin, UiRoot, UiTween,
};
use regia_vfx::{SpawnEffect, VfxPlugin, VfxRuntimePlugin, VfxScene, VfxSettings};
use serde_json::{Value, json};

/// A hang guard only: nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(900);
const CALL_TIMEOUT_MS: u64 = 60_000;
const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
/// The host's fixed step.
const FIXED_STEP: f64 = 0.02;
const FRAMES: u64 = 10;
/// Frames before the first one compared: a system starts, spawns or loads during them.
const SETTLED: usize = 3;
/// Seconds a clock kept in `f32` may be off per frame.
const TOLERANCE: f64 = 1.0e-4;

const PAGE: &str = include_str!("../../../book/agents/render-out.md");

/// One app, and so one GPU device, at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The clock column of the page's system table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    /// `Time::delta` per frame.
    Render,
    /// `Time::sim_delta` per frame.
    Simulation,
    /// One fixed step per frame drawn, on neither clock.
    DrawnFrame,
}

/// The rows of the page's system table, in order.
fn page_rows() -> Vec<(String, Clock)> {
    let table = PAGE
        .split("| System | Clock | What it covers |")
        .nth(1)
        .expect("render-out.md has the system table");
    table
        .lines()
        .skip(2)
        .take_while(|line| line.starts_with('|'))
        .map(|line| {
            let mut cells = line.trim_matches('|').split('|').map(str::trim);
            let name = cells.next().expect("a system").to_string();
            let clock = match cells.next().expect("a clock") {
                "render" => Clock::Render,
                "simulation" => Clock::Simulation,
                "drawn frame" => Clock::DrawnFrame,
                other => panic!("{name}: `{other}` is no clock"),
            };
            (name, clock)
        })
        .collect()
}

/// The clock the page gives `system`.
fn documented(system: &str) -> Clock {
    page_rows()
        .into_iter()
        .find(|(name, _)| name == system)
        .unwrap_or_else(|| panic!("render-out.md has no row `{system}`"))
        .1
}

/// One app frame of the job, read after every system of the frame ran.
#[derive(Clone, Copy, Debug)]
struct Row {
    /// `Time::delta`, s.
    render: f64,
    /// `Time::sim_delta`, s.
    simulation: f64,
    /// The measured system's own clock, s.
    value: f64,
}

type Probe = Box<dyn Fn(&mut World) -> Option<f64> + Send + Sync>;

/// Reads the measured system's own clock; `None` until it runs.
#[derive(Resource)]
struct RowProbe(Probe);

#[derive(Resource, Clone, Default)]
struct RowLog(Arc<Mutex<Vec<Row>>>);

/// `Last`: a frame counts when the job moved the render clock.
fn record(world: &mut World) {
    let (render, simulation) = {
        let time = world.resource::<Time>();
        (time.delta().as_secs_f64(), time.sim_delta().as_secs_f64())
    };
    if render == 0.0 {
        return;
    }
    let value = world.resource_scope(|world, probe: Mut<RowProbe>| (probe.0)(world));
    if let Some(value) = value {
        world.resource::<RowLog>().0.lock().expect("log").push(Row {
            render,
            simulation,
            value,
        });
    }
}

/// Every frame past the first `settled` moved the measured clock by one step of `clock`.
fn assert_clock(system: &str, rows: &[Row], settled: usize) {
    let clock = documented(system);
    assert!(
        rows.len() >= settled + 4,
        "{system}: too few measured frames: {rows:?}"
    );
    for pair in rows[settled..].windows(2) {
        let row = pair[1];
        assert!(
            (row.simulation - 0.5 * row.render).abs() < 1.0e-9,
            "the job runs at half speed: {row:?}"
        );
        let expected = match clock {
            Clock::Render => row.render,
            Clock::Simulation => row.simulation,
            Clock::DrawnFrame => FIXED_STEP,
        };
        let moved = row.value - pair[0].value;
        assert!(
            (moved - expected).abs() < TOLERANCE,
            "{system} is documented on the {clock:?} clock ({expected} s per frame) and moved {moved} s: \
             {rows:?}"
        );
    }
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

fn quad() -> Arc<CpuMesh> {
    let vertex = |x, y| LabVertex::from_pos_normal_uv([x, y, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]);
    Arc::new(CpuMesh {
        vertices: vec![
            vertex(-0.3, -0.4),
            vertex(0.3, -0.4),
            vertex(0.3, 0.4),
            vertex(-0.3, 0.4),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    })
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

/// Renders `frames` frames at `fps` and half speed into `out/<name>` and returns the manifest.
fn half_speed(client: &mut Client, out: &Path, name: &str, fps: u32, frames: u64, extra: Value) -> Value {
    let mut params = json!({
        "out": out.join(name).display().to_string(), "name": name, "frames": frames, "fps": fps,
        "width": WIDTH, "height": HEIGHT, "hud": false,
        "time_map": [{ "frame": 0, "scale": 0.5 }],
    });
    params
        .as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    let started = call(client, "render.out_start", params);
    let job = started["job"].as_u64().expect("job id");
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while Instant::now() < deadline {
        let progress = call(client, "render.out_progress", json!({ "job": job }));
        if progress["status"] != json!("running") && progress["status"] != json!("cancelling") {
            assert_eq!(progress["status"], json!("done"), "{name}: {progress}");
            let manifest = out.join(name).join(format!("{name}_render_out.json"));
            return serde_json::from_slice(&std::fs::read(manifest).expect("manifest")).expect("json");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("render-out job {job} did not finish");
}

/// A fresh headless app with a lit quad, a 50 Hz fixed loop and a paused clock, changed by `setup`
/// (which gets the project folder); runs `script` against its agent with the output and project
/// folders and returns the frames `probe` measured.
fn run(
    tag: &str,
    setup: impl FnOnce(&mut App, &Path),
    probe: impl Fn(&mut World) -> Option<f64> + Send + Sync + 'static,
    script: impl FnOnce(&mut Client, &Path, &Path) + Send + 'static,
) -> Vec<Row> {
    let project = regia_test_utils::unique_drive_project(&format!("render-out-two-clocks-{tag}"));
    std::fs::create_dir_all(&project).expect("project dir");
    let out = project.join("out");
    let log = RowLog::default();

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    });
    enable_fixed_step(&mut app, 1.0 / FIXED_STEP);
    // Paused until a job takes the clock, so nothing depends on the client's speed.
    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);
    app.insert_resource(settings());
    app.insert_resource(Environment::new(false, 18_000.0).with_double_sided(true));
    app.insert_resource(log.clone());
    app.insert_resource(RowProbe(Box::new(probe)));
    app.add_systems(Last, record);

    let camera = Transform::from_translation(Vec3::new(0.0, 0.0, 2.6));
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
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        MeshRenderer::new(quad(), material),
        DirectionalLight {
            direction: [0.0, 0.0, -1.0],
            color: [1.0, 1.0, 1.0],
            illuminance: 60_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
    setup(&mut app, &project);

    let ok = Arc::new(AtomicBool::new(false));
    let flag = ok.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let script_project = project.clone();
    let thread = std::thread::Builder::new()
        .name(format!("render-out-two-clocks-{tag}"))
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
            script(&mut client, &out, &script_project);
            flag.store(true, Ordering::Relaxed);
        })
        .expect("spawn script");

    app.finish_plugins();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !ok.load(Ordering::Relaxed) && !thread.is_finished() && Instant::now() < deadline {
        app.update();
    }
    thread.join().expect("script finished");
    drop(app);
    let _ = std::fs::remove_dir_all(&project);
    log.0.lock().expect("log").clone()
}

/// [`run`] with one 25 fps job.
fn run_job(
    tag: &str,
    setup: impl FnOnce(&mut App, &Path),
    probe: impl Fn(&mut World) -> Option<f64> + Send + Sync + 'static,
) -> Vec<Row> {
    run(tag, setup, probe, |client, out, _| {
        half_speed(client, out, "job", 25, FRAMES, json!({}));
    })
}

/// The one component `C` of the world, read by `read`.
fn single<C: Component>(world: &mut World, read: impl Fn(&C) -> f64) -> Option<f64> {
    let mut query = world.query::<&C>();
    query.iter(world).next().map(read)
}

/// A two-key curve whose value is the time.
fn seconds_curve(duration: f32) -> TrackCurve<f32> {
    TrackCurve::Animated {
        times: vec![0.0, duration],
        values: vec![0.0, duration],
        exact_rotation: false,
    }
}

/// The joint the skeletal clip moves up by one meter per clip second.
#[derive(Resource)]
struct Joint(Entity);

#[test]
fn skeletal_animation() {
    let _serial = serial();
    let rows = run_job(
        "skeletons",
        |app, _| {
            app.add_plugins(AnimationPlugin);
            let skeleton =
                Skeleton::from_local_bind(vec!["root".into()], vec![None], vec![LocalBind::default()])
                    .expect("a skeleton");
            let skinned = spawn_skeleton(app.world_mut(), Arc::new(skeleton));
            app.insert_resource(Joint(skinned.joints[0]));
            let mut clip = AnimationClip::empty("rise", 10.0);
            clip.tracks.push(JointTrack {
                joint: 0,
                translations: TrackCurve::Animated {
                    times: vec![0.0, 10.0],
                    values: vec![Vec3::ZERO, Vec3::new(0.0, 10.0, 0.0)],
                    exact_rotation: false,
                },
                rotations: TrackCurve::Static(Quat::IDENTITY),
                scales: TrackCurve::Static(Vec3::ONE),
            });
            app.world_mut()
                .spawn((Transform::default(), skinned, Animator::single(clip, true)));
        },
        |world| {
            let joint = world.resource::<Joint>().0;
            world.get::<Transform>(joint).map(|t| f64::from(t.translation.y))
        },
    );
    assert_clock("Animation: skeletons", &rows, SETTLED);
    assert_eq!(documented("Animation: skeletons"), Clock::Render);
}

#[test]
fn crowd_animation() {
    let _serial = serial();
    let rows = run_job(
        "crowds",
        |app, _| {
            app.add_plugins(CrowdAnimationPlugin);
        },
        |world| {
            let crowd = world.resource::<CrowdAnimation>();
            Some(crowd.0.stats().step as f64 * FIXED_STEP)
        },
    );
    assert_clock("Animation: crowds", &rows, SETTLED);
    assert_eq!(documented("Animation: crowds"), Clock::Simulation);
}

#[test]
fn property_animation() {
    let _serial = serial();
    let rows = run_job(
        "properties",
        |app, _| {
            app.add_plugins(AnimationPlugin);
            app.register_type::<Transform>();
            let mut clip = AnimationClip::empty("lift", 10.0);
            clip.property_tracks.push(PropertyTrack {
                path: "Transform.translation.y".into(),
                curve: seconds_curve(10.0),
                pre: Default::default(),
                post: Default::default(),
            });
            app.world_mut().spawn((
                Transform::default(),
                PropertyAnimator {
                    clip: Arc::new(clip),
                    time: 0.0,
                    speed: 1.0,
                    looping: true,
                },
            ));
        },
        |world| single::<PropertyAnimator>(world, |a| f64::from(a.time)),
    );
    assert_clock("Animation: properties", &rows, SETTLED);
    assert_eq!(documented("Animation: properties"), Clock::Simulation);
}

/// One burst that outlives the job.
const PUFF: &str = r##"(
    version: 4, name: "puff", system: (budget: 64),
    emitters: [(
        name: "puffs", delay: 0.0,
        spawn: (mode: Burst(8), lifetime: (min: 8.0, max: 9.0)),
        init: (
            shape: Sphere(radius: (min: 0.0, max: 0.2), surface: false),
            velocity: (mode: Directional(dir: (0.0, 1.0, 0.0), spread: 30.0, speed: (min: 0.1, max: 0.2))),
            size: (min: 0.1, max: 0.2), color: [(t: 0.0, color: "#f0e0c0")],
        ),
        update: (gravity: (0.0, 0.0, 0.0), drag: 0.2, alpha_over_life: [(t: 0.0, v: 0.8), (t: 1.0, v: 0.6)]),
        render: (mode: Billboard, sprite: SoftDisc, blend: Alpha, emissive: 1.0, screen_floor_px: 1.0),
    )],
)"##;

/// Spawns the burst on the job's opening frame.
fn spawn_puff(time: Res<Time>, mut done: Local<bool>, mut requests: MessageWriter<SpawnEffect>) {
    if *done || time.delta().is_zero() {
        return;
    }
    *done = true;
    requests.write(SpawnEffect {
        effect: "puff".into(),
        position: Vec3::ZERO,
        forward: Vec3::Z,
        seed: Some(7),
    });
}

#[test]
fn particles() {
    let _serial = serial();
    let rows = run_job(
        "particles",
        |app, project| {
            let library = project.join("vfx");
            std::fs::create_dir_all(&library).expect("library dir");
            std::fs::write(library.join("puff.vfx.ron"), PUFF).expect("write effect");
            app.insert_resource(VfxSettings {
                library_dir: Some(library),
                ..VfxSettings::default()
            });
            app.add_plugins((VfxPlugin, VfxRuntimePlugin));
            app.add_systems(Update, spawn_puff);
        },
        |world| {
            let stats = world.resource::<VfxScene>().budget_stats();
            stats.instances.first().map(|i| f64::from(i.age))
        },
    );
    assert_clock("Particles", &rows, SETTLED);
    assert_eq!(documented("Particles"), Clock::Render);
}

/// A flag of 6 × 6 vertices, 0.1 m apart, held by its top row.
fn flag() -> Arc<ClothAsset> {
    let (cols, step) = (6u32, 0.1);
    let mut sheet = SimMeshInput::default();
    for r in 0..cols {
        for c in 0..cols {
            sheet
                .positions
                .push(Vec3::new(c as f32 * step, -(r as f32) * step, 0.0));
            sheet.uvs.push([c as f32 / 5.0, r as f32 / 5.0]);
        }
    }
    for r in 0..cols - 1 {
        for c in 0..cols - 1 {
            let i = r * cols + c;
            sheet.triangles.push([i, i + cols, i + 1]);
            sheet.triangles.push([i + 1, i + cols, i + cols + 1]);
        }
    }
    let source = ClothSource::from_ron_str(
        r#"(format_version: 1, name: "flag", sim_mesh: (source: "flag.glb", node: "Flag"),
            params: (substeps: 4, damping: 0.5),
            maps: { "reach": Sparse(default: 10.0, entries: [(0, 0.0), (1, 0.0), (2, 0.0), (3, 0.0), (4, 0.0), (5, 0.0)]) })"#,
    )
    .expect("parses");
    Arc::new(ClothAsset::cook(&source, &sheet, None, &[]).expect("cooks"))
}

#[test]
fn cloth() {
    let _serial = serial();
    let rows = run_job(
        "cloth",
        |app, _| {
            app.add_plugins(ClothGluePlugin);
            app.world_mut().spawn((
                ClothSim::new(flag()),
                Transform::default(),
                GlobalTransform::default(),
            ));
        },
        |world| single::<ClothOutput>(world, |o| o.steps as f64 * FIXED_STEP),
    );
    assert_clock("Cloth", &rows, SETTLED);
    assert_eq!(documented("Cloth"), Clock::Simulation);
}

#[test]
fn water() {
    let _serial = serial();
    let rows = run_job(
        "water",
        |app, _| {
            app.add_plugins(WaterPlugin);
        },
        |world| Some(world.resource::<WaterClock>().seconds()),
    );
    assert_clock("Water", &rows, SETTLED);
    assert_eq!(documented("Water"), Clock::Simulation);
}

/// The swash solver advances one fixed step per frame drawn, whatever either clock did. At 100 fps
/// and half speed a frame is 10 ms of render time and 5 ms of simulation time, and the sheet still
/// moves by 20 ms.
#[test]
fn swash_sheet() {
    let _serial = serial();
    let rows = run(
        "swash",
        |app, _| {
            app.add_plugins(WaterPlugin);
            app.insert_resource(RenderDevice::headless().expect("headless GPU"));
            app.insert_resource(RuntimeRenderer::default());
            app.insert_resource(SwashSettings {
                enabled: true,
                config: SwashConfig {
                    strip_size: [24.0, 24.0],
                    cell_size: 0.5,
                    rim_width: 4.0,
                    ..SwashConfig::default()
                },
                generation: 1,
                ..SwashSettings::default()
            });
            app.world_mut().spawn(WaterBody::plane(
                [0.0, 0.0, 0.0],
                [40.0, 40.0],
                WaterLook::ocean(),
            ));
        },
        |world| Some(f64::from(world.resource::<SwashWetnessMask>().sim_time_s)),
        |client, out, _| {
            half_speed(client, out, "job", 100, 20, json!({}));
        },
    );
    // The solver reads the fixed step from the water clock, which has it after the opening tick:
    // the fourth frame at 5 ms each.
    assert_clock("Water: swash sheet", &rows, 8);
    assert_eq!(documented("Water: swash sheet"), Clock::DrawnFrame);
}

/// A flat 0.1 s burst.
fn burst() -> SoundAsset {
    SoundAsset::from_clip(&SoundClip::new(vec![0.5; 4_800], 48_000).expect("a valid clip"))
}

/// Plays the burst on `Sfx` once, 0.2 s into the job's render time.
fn ping(time: Res<Time>, mut audio: ResMut<Audio>, mut fired: Local<bool>) {
    if *fired || time.elapsed_secs() < 0.2 {
        return;
    }
    *fired = true;
    let params = PlaybackParams {
        bus: Some("Sfx".into()),
        ..PlaybackParams::default()
    };
    if let Err(error) = audio.play_asset(&burst(), params) {
        panic!("play: {error}");
    }
}

/// The left channel of a PCM16 stereo WAV (after its 44-byte header).
fn left_channel(path: &Path) -> Vec<i16> {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&bytes[..4], b"RIFF");
    bytes[44..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// The stem of a 20-frame half-speed job at 25 fps: its length and its loud samples, both in
/// samples at 48 kHz, and the manifest's `audio.clock`. `timeline` `None` leaves the default.
fn stem(tag: &str, timeline: Option<&'static str>) -> (usize, usize, String) {
    let result = Arc::new(Mutex::new(None));
    let slot = result.clone();
    run(
        tag,
        |app, _| {
            app.insert_resource(AudioSettings {
                headless: true,
                ..AudioSettings::default()
            });
            app.add_plugins(AudioPlugin);
            app.add_systems(Update, ping.before(regia::audio::drain_one_shots));
        },
        |_| None,
        move |client, out, _| {
            let mut audio = json!({ "format": "pcm16", "stems": ["Sfx"] });
            if let Some(timeline) = timeline {
                audio["timeline"] = json!(timeline);
            }
            let manifest = half_speed(client, out, "job", 25, 20, json!({ "audio": audio }));
            let samples = left_channel(&out.join("job").join("job_audio_Sfx.wav"));
            let loud = samples.iter().filter(|s| s.unsigned_abs() > 1_000).count();
            let clock = manifest["audio"]["clock"].as_str().expect("clock").to_string();
            *slot.lock().expect("slot") = Some((samples.len(), loud, clock));
        },
    );
    let stem = result.lock().expect("slot").take();
    stem.expect("the script ran")
}

/// A stem cannot be probed per frame, so its length and the length of a 0.1 s sound in it tell the
/// clock: on the render clock the sound keeps its 4,800 samples in a stem as long as the video.
#[test]
fn audio_stems() {
    let _serial = serial();
    let video = 20 * 48_000 / 25;
    let near = |loud: usize, expected: usize| loud.abs_diff(expected) <= expected / 10;

    let (length, loud, clock) = stem("audio-default", None);
    assert_eq!(documented("Audio stems"), Clock::Render);
    assert_eq!(clock, "render", "the default timeline");
    assert_eq!(length, video, "as long as the video");
    assert!(near(loud, 4_800), "at its normal speed: {loud} loud samples");

    // The two timelines the page names beside the default follow the simulation clock.
    let (length, loud, clock) = stem("audio-output", Some("output"));
    assert_eq!(clock, "sim");
    assert_eq!(length, video, "stretched to the video");
    assert!(near(loud, 9_600), "at half speed: {loud} loud samples");

    let (length, loud, clock) = stem("audio-sim", Some("sim"));
    assert_eq!(clock, "sim");
    assert_eq!(length, video / 2, "as long as the simulation");
    assert!(near(loud, 4_800), "at its normal speed: {loud} loud samples");
}

#[test]
fn camera_shots() {
    let _serial = serial();
    let rows = run_job(
        "shots",
        |app, _| {
            let sequence = ShotSequence::from_ron(
                r#"(version: 2, name: "hold", fps: 30.0, shots: [(
                    name: "hold", duration: 100.0,
                    camera: (
                        path: (keys: [(time: 0.0, position: (0.0, 0.0, 2.6))], look_at: Point((0.0, 0.0, 0.0))),
                        fov: [(time: 0.0, value: 51.57)],
                    ),
                    fade_in: 0.0,
                )])"#,
            )
            .expect("parses");
            // The agent plugin installs the player.
            let mut player = app.world_mut().resource_mut::<ShotPlayer>();
            player.load(sequence);
            player.play();
        },
        |world| Some(world.resource::<ShotPlayer>().time()),
    );
    assert_clock("Camera shots", &rows, SETTLED);
    assert_eq!(documented("Camera shots"), Clock::Render);
}

/// The UI without a window: the messages a window would register.
fn add_ui(app: &mut App) {
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
}

#[test]
fn ui() {
    let _serial = serial();
    let rows = run_job(
        "ui",
        |app, _| {
            add_ui(app);
            app.world_mut().spawn((
                UiRoot::default(),
                NodeStyle::new(Style::default()),
                UiTween::new(Tween::to(TweenProperty::Opacity, TweenValue::Number(1.0), 100.0)),
            ));
        },
        |world| single::<UiTween>(world, |t| f64::from(t.elapsed)),
    );
    assert_clock("UI", &rows, SETTLED);
    assert_eq!(documented("UI"), Clock::Render);
}

#[test]
fn ui_subtitles() {
    let _serial = serial();
    let rows = run_job(
        "subtitles",
        |app, _| add_ui(app),
        |world| Some(world.resource::<SubtitleQueue>().now()),
    );
    assert_clock("UI: subtitles", &rows, SETTLED);
    assert_eq!(documented("UI: subtitles"), Clock::Simulation);
}

#[test]
fn physics() {
    let _serial = serial();
    let rows = run_job(
        "physics",
        |app, _| {
            app.add_plugins(PhysicsPlugin);
            app.world_mut().spawn((
                Transform::default(),
                RigidBody {
                    gravity_scale: 0.0,
                    can_sleep: false,
                    linear_damping: 0.0,
                    ..RigidBody::dynamic()
                },
                Collider::default(),
                Velocity {
                    linear: Vec3::X,
                    angular: Vec3::ZERO,
                },
            ));
        },
        // One meter per second along x: the distance is the time.
        |world| single::<PhysicsPose>(world, |p| f64::from(p.translation.x)),
    );
    assert_clock("Physics", &rows, SETTLED);
    assert_eq!(documented("Physics"), Clock::Simulation);
}

/// A replay of `ticks` ticks at 60 Hz with no fulls: enough for the clock.
fn write_replay(project: &Path, ticks: u32) -> PathBuf {
    let header = ReplayHeader {
        version: 3,
        tick_rate: 60,
        ..ReplayHeader::default()
    };
    let mut writer = SyntheticReplay::new(&header);
    for tick in 0..=ticks {
        writer = writer.inputs(tick, &[]);
    }
    let path = project.join("clock.replay");
    std::fs::write(&path, writer.finish()).expect("write replay");
    path
}

#[test]
fn replays() {
    let _serial = serial();
    let rows = run(
        "replays",
        |_, _| {},
        |world| {
            let sim = world.get_resource::<ReplaySim>()?;
            sim.file()?;
            Some((f64::from(sim.tick()) + sim.tick_fraction()) / 60.0)
        },
        |client, out, project| {
            let path = write_replay(project, 2_000);
            call(
                client,
                "replay.load",
                json!({ "path": path.display().to_string() }),
            );
            call(
                client,
                "replay.play",
                json!({ "from_tick": 300, "speed": 1, "start": "render_out" }),
            );
            half_speed(client, out, "job", 25, FRAMES, json!({}));
            call(client, "replay.pause", json!({}));
        },
    );
    assert_clock("Replays", &rows, SETTLED);
    assert_eq!(documented("Replays"), Clock::Simulation);
}

/// Records a server session of `ticks` ticks at the game's fixed rate, so a 25 fps frame is a whole number of
/// ticks: the replay reports its position in whole ticks.
fn record_session(path: &Path, ticks: usize) {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 5, |world: &mut World| {
        let mut fixed = FixedTime::default();
        fixed.hz = 1.0 / FIXED_STEP;
        world.insert_resource(fixed);
    });
    hub.add_client();
    hub.server
        .world
        .spawn((Replicated::default(), Transform::default()));
    hub.run(2);
    start_recording(&mut hub.server.world, path, RecorderConfig::default()).expect("records");
    hub.run(ticks);
    stop_recording(&mut hub.server.world).expect("stops");
}

/// The replay opens paused and starts with the job: outside a job `RealTime` is the wall clock.
fn play_with_the_job(time: Res<Time>, mut done: Local<bool>, player: Option<ResMut<NetReplayPlayer>>) {
    if let Some(mut player) = player
        && !*done
        && !time.delta().is_zero()
    {
        player.play();
        *done = true;
    }
}

#[test]
fn network_replays() {
    let _serial = serial();
    let rows = run_job(
        "net-replays",
        |app, project| {
            let path = project.join("match.netdemo");
            record_session(&path, 120);
            app.add_plugins(NetPlugin {
                mode: NetMode::Client,
            });
            let mut settings = app.world_mut().resource_mut::<NetSettings>();
            settings.replication.state_channel = StateChannel::Reliable;
            settings.replication.send_every_ticks = 1;
            app.add_plugins((SpectatorPlugin, NetReplayPlugin));
            app.add_systems(Update, play_with_the_job);
            let options = ReplayOptions {
                paused: true,
                ..ReplayOptions::default()
            };
            open_replay(app.world_mut(), &path, options).expect("opens");
        },
        |world| {
            let state = replay_state(world)?;
            assert_eq!(state.error, None, "playback runs");
            Some(state.seconds)
        },
    );
    assert_clock("Replays: network", &rows, SETTLED);
    assert_eq!(documented("Replays: network"), Clock::Render);
}

/// A table row without a test, or a test without a row, fails.
#[test]
fn the_page_and_the_tests_name_the_same_rows() {
    let page: BTreeSet<String> = page_rows().into_iter().map(|(name, _)| name).collect();
    let marker = concat!("documented", "(\"");
    let tested: BTreeSet<String> = include_str!("render_out_two_clocks.rs")
        .split(marker)
        .skip(1)
        .map(|rest| rest.split('"').next().expect("a quoted name").to_string())
        .collect();
    assert_eq!(page, tested);
    assert_eq!(page_rows().len(), page.len(), "a system has one row");
}
