// SPDX-License-Identifier: MPL-2.0
//! Spec 50 § 7 (post-v0.5.0 wave 4): a render-out job runs every free-standing video player in
//! `Lockstep` on the job's own frame step, and gives each its clock back when the job ends. The
//! media-side rule is tested in `regia_media` (`post05_api`); this test drives a real
//! `render.out_job` over the agent protocol on lavapipe with a `VideoPlayer` on the default `Game`
//! clock, so the job's own start hook (`render_out/mod.rs`, which inserts
//! `regia_media::VideoRenderLockstep`) is covered end to end. Frame counts only, never wall clock
//! (the deadlines below are hang guards).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regia::prelude::*;
use regia_agent::client::Client;
use regia_agent::endpoint;
use regia_app::enable_fixed_step;
use regia_media::mux::{PatternClip, pattern_index};
use regia_media::player::ClockMode;
use regia_media::plugin::MediaFiles;
use regia_media::{MediaPlugin, VideoFramePlugin, VideoMaterial, VideoPlayer, VideoPlayerState};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, LabVertex, MeshRenderer, PostSettings,
    RenderPlugin, RenderProfilePreset, RenderSettings, VideoSlot,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// A hang guard only: nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(600);
const CALL_TIMEOUT_MS: u64 = 60_000;
/// One second of output at 25 fps.
const FRAMES: u32 = 25;
/// The output frame rate.
const OUT_FPS: u32 = 25;
/// The source runs at 50 fps, so each output frame moves two source pictures on. Both periods are
/// whole milliseconds (40 ms and 20 ms): WebM timestamps are milliseconds, so a 60 fps clip under a
/// 1/30 s step lands on 1, 2, 3 pictures per frame by the integer rule, which is right but not a
/// constant stride to assert.
const SOURCE_FPS: u32 = 50;

const JOB: &str = "(version: 2, name: \"player\", out: \"out\", \
     output: (width: Some(32), height: Some(24), fps: Some(25), hud: Some(false)), \
     takes: [(name: \"all\", range: Frames(start: 0, end: 25))])";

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

/// One update in which the game clock moved: the player's clock, the clock a render-out replaced,
/// the picture shown and the drop counter.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seen {
    clock: ClockMode,
    forced_from: Option<ClockMode>,
    index: Option<u32>,
    dropped: u64,
}

#[derive(Resource, Clone, Default)]
struct Log(Arc<Mutex<Vec<Seen>>>);

#[derive(Resource)]
struct Player(Entity);

/// `Last`: what the player shows on a frame whose clock moved (the job's frames; the app's own
/// time is paused).
fn record(time: Res<Time>, player: Res<Player>, mut states: Query<&mut VideoPlayerState>, log: Res<Log>) {
    if time.delta().is_zero() {
        return;
    }
    let Ok(mut state) = states.get_mut(player.0) else {
        return;
    };
    let forced_from = state.render_lockstep_from();
    let core = state.core_mut();
    let seen = Seen {
        clock: core.clock(),
        forced_from,
        index: core.presented().map(|p| pattern_index(&p.planes[0])),
        dropped: core.stats().frames_dropped,
    };
    log.0.lock().expect("log").push(seen);
}

/// The acceptance (spec 50 § 7, the render-out half deferred by post05-video-remainder): every job
/// frame runs the `Game` player in `Lockstep` (two source pictures per 25 fps output frame, none
/// dropped), and once the job is over the player is back on `Game`.
#[test]
fn a_render_out_job_runs_a_game_clock_player_in_lockstep_and_gives_the_clock_back() {
    let project = regia_test_utils::unique_drive_project("render-out-video-player");
    let mut files = MediaFiles::default();
    files.insert(
        "movies/a.webm",
        PatternClip::new(16, 8, 4 * SOURCE_FPS, SOURCE_FPS).to_webm(),
    );
    let mut app = App::new();
    app.insert_resource(files);
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
        MediaPlugin,
        VideoFramePlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    });
    let log = Log::default();
    app.insert_resource(log.clone());
    app.add_systems(Last, record);
    enable_fixed_step(&mut app, 60.0);
    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    app.insert_resource(settings);
    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 2.6));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
            ..Camera::default()
        },
    ));
    let player = VideoPlayer::new("movies/a.webm");
    assert_eq!(player.clock, ClockMode::Game, "the default clock");
    let entity = app.world_mut().spawn(player).id();
    app.insert_resource(Player(entity));
    // A screen showing the player's picture, so the job's frames carry it.
    let screen = Transform::default();
    app.world_mut().spawn((
        screen,
        GlobalTransform(screen.compute_affine()),
        MeshRenderer::new(
            Arc::new(CpuMesh {
                vertices: vec![
                    LabVertex::from_pos_normal_uv([-0.9, -0.7, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
                    LabVertex::from_pos_normal_uv([0.9, -0.7, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
                    LabVertex::from_pos_normal_uv([0.0, 0.9, 0.0], [0.0, 0.0, 1.0], [0.5, 1.0]),
                ],
                indices: vec![0, 1, 2],
            }),
            Arc::new(CpuMaterial {
                base_color: [0.8, 0.4, 0.1, 1.0],
                ..CpuMaterial::default()
            }),
        ),
        VideoMaterial {
            player: entity,
            slot: VideoSlot::Emissive,
        },
    ));

    let ok = Arc::new(AtomicBool::new(false));
    let flag = ok.clone();
    let slot = Arc::new(Mutex::new(None));
    let result = slot.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let thread = std::thread::Builder::new()
        .name("render-out-video-player".into())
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
            let started = call(&mut client, "render.out_job", json!({ "job": JOB }));
            let job = started["job"].as_u64().expect("job id");
            let finished = loop {
                let progress = call(
                    &mut client,
                    "render.out_progress",
                    json!({ "job": job, "hashes": true }),
                );
                if progress["status"] != json!("running") {
                    break progress;
                }
                assert!(Instant::now() < deadline, "the job did not finish");
                std::thread::sleep(Duration::from_millis(20));
            };
            *result.lock().expect("slot") = Some(finished);
            flag.store(true, Ordering::Relaxed);
        })
        .expect("spawn script");

    app.finish_plugins();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !ok.load(Ordering::Relaxed) && !thread.is_finished() && Instant::now() < deadline {
        app.update();
    }
    thread.join().expect("script finished");
    let finished = slot.lock().expect("slot").take().expect("the script ran");
    assert_eq!(finished["status"], json!("done"), "{finished}");
    // The job is over: the next updates give the player its own clock back.
    for _ in 0..3 {
        app.update();
    }
    let state = app.world().get::<VideoPlayerState>(entity).expect("player state");
    let (clock_after, forced_after) = (state.core().clock(), state.render_lockstep_from());
    let _ = std::fs::remove_dir_all(&project);

    let seen = log.0.lock().expect("log").clone();
    assert!(
        seen.len() >= FRAMES as usize,
        "every job frame moved the clock: {} recorded ({seen:?})",
        seen.len()
    );
    for (k, s) in seen.iter().enumerate() {
        assert_eq!(
            (s.clock, s.forced_from),
            (ClockMode::Lockstep, Some(ClockMode::Game)),
            "job frame {k}: the render-out runs the Game player in Lockstep ({seen:?})"
        );
        assert_eq!(s.dropped, 0, "job frame {k}: Lockstep drops nothing");
    }
    // Two source pictures per output frame, from the first frame that shows a picture on.
    let shown: Vec<u32> = seen.iter().filter_map(|s| s.index).collect();
    assert!(shown.len() >= FRAMES as usize - 1, "pictures shown: {shown:?}");
    for pair in shown.windows(2) {
        assert_eq!(
            pair[1],
            pair[0] + SOURCE_FPS / OUT_FPS,
            "one 25 fps frame = two pictures: {shown:?}"
        );
    }
    // The picture reaches the frames: the scene is otherwise static, so the frames change only
    // because the screen shows the moving clip. (Two pictures can tone-map to the same pixels at
    // 32x24 under the bright emissive, so not every consecutive pair has to differ.)
    let hashes = finished["hashes"]["hashes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(hashes.len(), FRAMES as usize, "{finished}");
    let distinct: std::collections::BTreeSet<String> = hashes.iter().map(Value::to_string).collect();
    assert!(
        distinct.len() >= FRAMES as usize / 3,
        "the clip moves the frames: {} distinct hashes of {FRAMES}",
        distinct.len()
    );
    assert_ne!(
        hashes[0], hashes[1],
        "the first two frames show different pictures"
    );
    assert_eq!(
        (clock_after, forced_after),
        (ClockMode::Game, None),
        "the player's own clock comes back after the job"
    );
}
