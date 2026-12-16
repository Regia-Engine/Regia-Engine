// SPDX-License-Identifier: MIT-0
//! Spawns do not hitch (`specs/27` § 2.4), measured through the agent protocol.
//!
//! A headless arena renders every frame through the live runtime main-frame renderer:
//! culling, shadows, forward, VFX and decals, with the residency keeper on, as
//! `DefaultPlugins` runs it. The agent dispatcher receives `play.hitch_report { "drive": "spawns" }`; the
//! drive spawns a crate (mesh, material, rigid body, collider), an effect, a decal and a
//! positional sound every 0.25 s and despawns the oldest crates. After the 3 s warm-up no spawn
//! may create a pipeline, bind group, buffer or texture or block on the GPU. Fresh hardware
//! GPU timestamps must stay below the existing 50 ms limit. CPU wall time is diagnostic.
//! Fixed 60 Hz simulation steps make the spawn workload independent of host scheduling.
//! `SPAWN_SOAK_WALLCLOCK=1` instead measures real frame intervals for manual pacing runs;
//! only that mode's interval percentiles describe performance (ADR-10647).
//!
//! `SPAWN_SOAK_SECONDS` (default 20) sets the measured time; `SPAWN_SOAK_SQUEEZE=MB[:MS][:file]`
//! reclaims MB of the process every MS during the run (a box short of memory, see
//! `regia_core::residency::MemorySqueeze`); `REGIA_KEEP_RESIDENT=0` turns the keeper off for
//! the A/B. `SPAWN_SOAK_JSON=<path>` writes the report. `SPAWN_SOAK_SPANS=1` times every span
//! (enabling them costs frame time: diagnosis only) and prints the slowest.
//!
//! `vfarm.sh --gpu auto -- cargo test --release -p arena --test spawn_hitch -- --nocapture`

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_audio::AudioSettings;
use regia_framework::settings::SettingsPath;
use regia_render::{ExtractedFrame, FrameTarget, GpuTimings, RenderDevice, RuntimeRenderer};
use serde_json::json;

use arena::spawn_drive::{DRIVE_NAME, SpawnDrive};
use arena::{ArenaConfig, ArenaSample, MatchRng};

const WARMUP_S: f64 = 3.0;
/// Match the original texture-target fixture's extent.
const EXTENT: u32 = 512;

/// A headless main frame uses the live window path without a surface or pixel readback.
/// Texture views alone do not advance their host's frame clock.
fn draw_headless_frame(
    device: Res<RenderDevice>,
    extracted: Res<ExtractedFrame>,
    mut runtime: ResMut<RuntimeRenderer>,
    warm: Option<Res<regia_render::GameFrameWarm>>,
) {
    if !extracted.is_renderable()
        || warm
            .as_deref()
            .is_some_and(regia_render::GameFrameWarm::holds_scene)
    {
        return;
    }
    let target = runtime.0.offscreen_target(&device, EXTENT, EXTENT, true);
    regia_render::render_extracted_into(
        &mut runtime.0,
        &device,
        &extracted,
        FrameTarget::full(&target.view, wgpu::TextureFormat::Rgba8UnormSrgb, EXTENT, EXTENT),
    )
    .expect("live runtime frame");
}

/// Per span name: entries and time inside it (ms) since the last [`SpanTimes::take`]. The test
/// takes it after every frame, so a long spawn frame shows where it went.
#[derive(Default)]
struct SpanTimes(Mutex<FrameSpans>);

impl SpanTimes {
    fn take(&self) -> FrameSpans {
        self.0
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default()
    }
}

/// One frame's spans: entries and ms per span name.
type FrameSpans = HashMap<&'static str, (u32, f64)>;

/// A span's mean (entries, ms) per spawn frame and per other frame.
type SpanRow<'a> = (&'a str, (f64, f64), (f64, f64));

/// Span time per name summed over a class of frames, and the frame count.
#[derive(Default)]
struct SpanSums {
    frames: u64,
    ms: HashMap<&'static str, (f64, f64)>,
}

impl SpanSums {
    fn add(&mut self, frame: &FrameSpans) {
        self.frames += 1;
        for (name, (calls, ms)) in frame {
            let entry = self.ms.entry(name).or_default();
            entry.0 += f64::from(*calls);
            entry.1 += ms;
        }
    }

    /// Mean entries and ms per frame.
    fn mean(&self, name: &str) -> (f64, f64) {
        let (calls, ms) = self.ms.get(name).copied().unwrap_or_default();
        let frames = self.frames.max(1) as f64;
        (calls / frames, ms / frames)
    }
}

/// The spans of one frame, longest first.
fn top_spans(frame: &FrameSpans, n: usize) -> String {
    let mut rows: Vec<(&str, (u32, f64))> = frame.iter().map(|(k, v)| (*k, *v)).collect();
    rows.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    rows.iter()
        .take(n)
        .map(|(name, (calls, ms))| match calls {
            1 => format!("{name} {ms:.1}"),
            _ => format!("{name} {ms:.1} ({calls}x)"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A `tracing` layer feeding [`SpanTimes`].
struct Timing(Arc<SpanTimes>);

impl<S> tracing_subscriber::Layer<S> for Timing
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_enter(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().replace(Instant::now());
        }
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let Some(ms) = span
            .extensions()
            .get::<Instant>()
            .map(|t| t.elapsed().as_secs_f64() * 1000.0)
        else {
            return;
        };
        if let Ok(mut times) = self.0.0.lock() {
            let entry = times.entry(span.name()).or_default();
            entry.0 += 1;
            entry.1 += ms;
        }
    }
}

fn seconds() -> f64 {
    std::env::var("SPAWN_SOAK_SECONDS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && (0.1..=3600.0).contains(v))
        .unwrap_or(20.0)
}

/// The agent's drive request switches the arena's spawn drive on for the run.
fn follow_hitch_drive(drive: Option<Res<regia_agent::HitchDrive>>, mut spawns: ResMut<SpawnDrive>) {
    spawns.active = drive.is_some_and(|d| d.name == DRIVE_NAME);
}

fn app(project: PathBuf, device: RenderDevice) -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.insert_resource(SettingsPath(None));
    app.insert_resource(ArenaConfig {
        bot_count: 4,
        local_player: false,
        score_limit: 1_000_000,
        warmup_secs: 0.0,
        match_secs: 3600.0,
        use_navmesh: false,
        brain: arena::BotBrainKind::Steering,
    });
    app.insert_resource(MatchRng::new(0x5A11));
    app.insert_resource(device);
    app.add_plugins((
        MinimalPlugins,
        regia_app::ResidencyPlugin::default(),
        regia_render::RenderPlugin { headless: true },
        ArenaSample,
        regia_vfx::VfxRuntimePlugin,
    ))
    .add_plugins(regia_agent::AgentPlugin)
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project),
    });
    app.add_systems(
        Update,
        follow_hitch_drive.before(arena::spawn_drive::drive_spawns),
    );
    app.add_systems(
        Render,
        draw_headless_frame.after(regia_render::render_texture_views),
    );
    // The HUD and input systems read these platform messages even headless (no window plugin).
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    // The caller selects fixed-step regression checks or real-interval diagnostics.
    app
}

#[test]
fn spawns_do_not_hitch_through_the_runtime_frame() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe): {err}"),
    };
    let info = device.adapter.get_info();
    let hardware = info.device_type != wgpu::DeviceType::Cpu;
    let metal_stage_boundaries = info.backend == wgpu::Backend::Metal
        && regia_render::GpuTimestampMode::from_features(device.adapter.features())
            == regia_render::GpuTimestampMode::PassBoundaries;
    let span_times = Arc::new(SpanTimes::default());
    if std::env::var_os("SPAWN_SOAK_SPANS").is_some_and(|v| v != "0") {
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::util::SubscriberInitExt as _;
        let _ = tracing_subscriber::registry()
            .with(Timing(Arc::clone(&span_times)))
            .try_init();
    }
    let seconds = seconds();
    let project = regia_test_utils::TempDir::new("spawn-hitch");

    let mut app = app(project.path().to_path_buf(), device);
    let wallclock = std::env::var_os("SPAWN_SOAK_WALLCLOCK").is_some_and(|v| v == "1");
    if !wallclock {
        regia_app::enable_fixed_step(&mut app, 60.0);
    }
    // The agent server starts in `Plugin::finish`.
    app.finish_plugins();
    app.update(); // Startup: the world, the bots and the camera
    if wallclock {
        // RealTime still names the start of the cold Startup draw. Catch that cost up
        // before capture, so its three-second warm-up starts at a current frame boundary.
        app.update();
    }

    // Exercise the same permission/parameter/handler path as a socket client, without a
    // racing connection thread or sleep-based endpoint discovery.
    let LocalReply::Pending(replies) = call_local(
        app.world_mut(),
        "play.hitch_report",
        json!({ "seconds": seconds, "warmup_s": WARMUP_S, "drive": DRIVE_NAME }),
        Some("spawn-hitch"),
    ) else {
        panic!("hitch report did not start");
    };

    let squeeze_settings = std::env::var("SPAWN_SOAK_SQUEEZE")
        .ok()
        .and_then(|v| regia_core::residency::SqueezeSettings::parse(&v));
    let mut squeeze = None;
    // Each measured frame's wall time and whether it spawned: the report says how many frames
    // were long, this says whether a spawn made them long.
    let mut frames: Vec<(f32, bool)> = Vec::new();
    let drive_started = Instant::now();
    let mut report = None;
    let mut gpu_work = GpuWork::default();
    let mut last_cpu_sample = 0;
    let mut rendered_frames = 0_u64;
    let (mut spawn_spans, mut other_spans) = (SpanSums::default(), SpanSums::default());
    let mut slow_spawns: Vec<(f32, f32, FrameSpans)> = Vec::new();
    let mut previous_ms = 0.0_f32;
    // A frame-count hang guard, never an elapsed-time assertion. The automatic-time mode
    // may need more updates when the machine renders faster than 60 Hz.
    let max_frames = if wallclock {
        100_000
    } else {
        ((WARMUP_S + seconds) * 60.0).ceil() as usize + 16
    };
    for frame_index in 0..max_frames {
        if squeeze.is_none()
            && let Some(settings) = squeeze_settings
            && app.world().contains_resource::<regia_agent::HitchDrive>()
        {
            squeeze = regia_core::residency::MemorySqueeze::start(settings);
            assert!(
                squeeze.is_some(),
                "SPAWN_SOAK_SQUEEZE needs a writable memory.reclaim"
            );
        }
        let before = app.world().resource::<SpawnDrive>().spawned();
        let frame = Instant::now();
        app.update();
        let ms = frame.elapsed().as_secs_f32() * 1000.0;
        let spawned_now = app.world().resource::<SpawnDrive>().spawned() > before;
        let spans = span_times.take();
        let renderer = &app.world().resource::<RuntimeRenderer>().0;
        let active = app.world().contains_resource::<regia_agent::HitchDrive>();
        let warmed = active
            && if wallclock {
                drive_started.elapsed().as_secs_f64() >= WARMUP_S
            } else {
                frame_index >= (WARMUP_S * 60.0) as usize
            };
        let cpu = renderer.cpu_timings();
        let fresh_cpu = cpu.sample_id != 0 && cpu.sample_id != last_cpu_sample;
        last_cpu_sample = cpu.sample_id;
        gpu_work.observe(
            renderer.gpu_timings(),
            cpu.frame_id.filter(|_| warmed && fresh_cpu),
        );
        if warmed && fresh_cpu {
            rendered_frames += 1;
        }
        if warmed {
            frames.push((ms, spawned_now));
            if spawned_now {
                spawn_spans.add(&spans);
                slow_spawns.push((ms, previous_ms, spans));
                slow_spawns.sort_by(|a, b| b.0.total_cmp(&a.0));
                slow_spawns.truncate(5);
            } else {
                other_spans.add(&spans);
            }
            previous_ms = ms;
        }
        if let Ok(response) = replies.try_recv() {
            assert!(response.error.is_none(), "{:?}", response.error);
            report = response.result;
            break;
        }
    }
    drop(squeeze);
    let mut report = report.expect("a hitch report within the frame-count guard");
    // This harness annotates its saved/printed artifact; the protocol response itself is
    // unchanged. A fixed-step report must remain identifiable without its surrounding log.
    report["test_time_source"] = json!(if wallclock { "automatic" } else { "fixed_60_hz" });
    report["intervals_are_synthetic"] = json!(!wallclock);
    report["test_render_frames"] = json!(rendered_frames);
    report["test_gpu_work"] = json!({
        "source": if metal_stage_boundaries { "fallback_no_timestamps" } else { "live_runtime_frame_timestamps" },
        "samples": gpu_work.ms.len(),
        "max_ms": gpu_work.ms.iter().copied().reduce(f32::max),
        "budget_ms": 50.0,
    });
    let spawned = app.world().resource::<SpawnDrive>().spawned();
    println!(
        "spawn hitch soak: {} s on {} ({}, wallclock={wallclock}), {spawned} spawn events, squeeze {:?}",
        seconds,
        app.world().resource::<RenderDevice>().adapter.get_info().name,
        if hardware { "hardware" } else { "CPU rasterizer" },
        squeeze_settings
    );
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    let spawn_frames: Vec<f32> = frames.iter().filter(|f| f.1).map(|f| f.0).collect();
    let long_spawn: Vec<f32> = spawn_frames.iter().copied().filter(|ms| *ms > 50.0).collect();
    let long_other = frames.iter().filter(|f| !f.1 && f.0 > 50.0).count();
    let worst_spawn = spawn_frames.iter().copied().fold(0.0_f32, f32::max);
    let mut sorted = spawn_frames.clone();
    sorted.sort_by(f32::total_cmp);
    let p99_spawn = sorted.get(sorted.len() * 99 / 100).copied().unwrap_or(0.0);
    println!(
        "measured frames {}: spawn frames {} (p99 {p99_spawn:.2} ms, worst {worst_spawn:.2} ms, over 50 ms {}); \
         other frames over 50 ms {long_other}",
        frames.len(),
        spawn_frames.len(),
        long_spawn.len()
    );
    if let Ok(path) = std::env::var("SPAWN_SOAK_JSON") {
        regia_test_utils::write_atomic(
            std::path::Path::new(&path),
            serde_json::to_string_pretty(&report)
                .expect("report JSON")
                .as_bytes(),
        )
        .expect("write report");
    }
    assert!(report.get("error").is_none(), "{report}");
    let expected = ((WARMUP_S + seconds) / 0.25 * 0.5) as u64;
    assert!(spawned >= expected, "{spawned} spawn events (want >= {expected})");
    if !wallclock {
        let expected = ((WARMUP_S + seconds) / 0.25).floor() as u64;
        assert!(
            spawned >= expected,
            "fixed-step drive missed spawns: {spawned}, want {expected}"
        );
        let measured = report["frames"].as_u64().expect("measured frame count");
        assert!(
            measured >= (seconds * 60.0).floor() as u64,
            "short measurement: {report}"
        );
    }
    assert!(!spawn_frames.is_empty(), "no measured spawn frames: {report}");
    assert!(
        rendered_frames > 0,
        "the runtime rendered no fresh frames: {report}"
    );
    let calls = &report["device_calls"];
    for key in [
        "pipelines",
        "bind_groups",
        "buffers",
        "textures",
        "blocking_polls",
    ] {
        assert_eq!(calls[key], 0, "{key} created after warm-up: {calls}");
    }
    assert_eq!(report["frames_with_creates"], 0, "{report}");
    if !spawn_spans.ms.is_empty() {
        // What a spawn frame spends more on than a frame without a spawn.
        let mut rows: Vec<SpanRow> = spawn_spans
            .ms
            .keys()
            .map(|name| (*name, spawn_spans.mean(name), other_spans.mean(name)))
            .collect();
        rows.sort_by(|a, b| (b.1.1 - b.2.1).total_cmp(&(a.1.1 - a.2.1)));
        println!("span ms (entries) per frame, spawn frames vs other frames (largest difference first):");
        for (name, spawn, other) in rows.iter().take(20) {
            println!(
                "  {name}: {:.3} ({:.2}) vs {:.3} ({:.2})",
                spawn.1, spawn.0, other.1, other.0
            );
        }
        println!("slowest spawn frames (the frame before in brackets):");
        for (ms, previous, spans) in &slow_spawns {
            println!("  {ms:.1} ms [{previous:.1}]: {}", top_spans(spans, 10));
        }
    }
    let gpu_samples = &gpu_work.ms;
    eprintln!(
        "fresh measured GPU frame ms ({} samples): {gpu_samples:?}",
        gpu_samples.len()
    );
    if metal_stage_boundaries {
        // ADR-10943: stage-boundary samples cannot bound the frame on this adapter.
        let problems = app.world().resource::<RuntimeRenderer>().0.frame_problems();
        assert!(problems.iter().any(|p| p.code == "fallback_no_timestamps"));
        assert!(gpu_samples.is_empty(), "{gpu_samples:?}");
        assert_eq!(report.get("gpu"), Some(&serde_json::Value::Null));
        assert_eq!(report.get("gpu_passes"), Some(&serde_json::Value::Null));
        assert_eq!(report["fresh_samples"]["gpu"], 0);
        assert_eq!(report["fresh_samples"]["cpu"], report["frames"]);
        assert_eq!(report["bound"]["unknown_frames"], report["frames"]);
    } else if hardware {
        assert!(
            gpu_work_within_budget(gpu_samples),
            "hardware GPU frames over 50 ms, invalid, or missing: {gpu_samples:?}; {report}"
        );
    }
}

/// Publication deduplication and source-frame filtering: a warm-up frame's timestamp can
/// resolve after the measurement starts, but its work is still outside the measured window.
#[derive(Default)]
struct GpuWork {
    last_sample: u64,
    first_frame: Option<u64>,
    ms: Vec<f32>,
}

impl GpuWork {
    fn observe(&mut self, sample: GpuTimings, measured_frame: Option<u64>) {
        if self.first_frame.is_none() {
            self.first_frame = measured_frame;
        }
        let fresh = sample.sample_id != 0 && sample.sample_id != self.last_sample;
        self.last_sample = sample.sample_id;
        if fresh
            && let (Some(frame), Some(first)) = (sample.frame_id, self.first_frame)
            && frame >= first
        {
            self.ms.push(sample.frame_ms);
        }
    }
}

#[test]
fn gpu_work_ignores_late_warmup_results_and_repeated_publications() {
    let sample = |sample_id, frame_id, frame_ms| GpuTimings {
        sample_id,
        frame_id,
        frame_ms,
        ..GpuTimings::default()
    };
    let mut work = GpuWork::default();
    work.observe(sample(0, None, 0.0), None);
    work.observe(sample(1, Some(1), 300.0), None); // warm-up
    work.observe(sample(2, Some(2), 300.0), Some(5)); // late warm-up publication
    work.observe(sample(2, Some(2), 300.0), Some(6)); // repeat
    work.observe(sample(3, None, 300.0), Some(7)); // no source frame
    assert!(work.ms.is_empty());
    work.observe(sample(4, Some(5), 2.0), Some(8)); // delayed measured frame
    work.observe(sample(4, Some(5), 2.0), Some(9)); // repeat
    work.observe(sample(5, Some(9), 50.001), Some(10)); // must retain a real miss
    assert_eq!(work.ms, [2.0, 50.001]);
    assert!(!gpu_work_within_budget(&work.ms));
}

/// The unchanged 50 ms bar applied to fresh GPU timestamps, never synthetic intervals or
/// CPU scheduler delays. Missing/invalid samples cannot certify a card run.
fn gpu_work_within_budget(samples: &[f32]) -> bool {
    !samples.is_empty()
        && samples
            .iter()
            .all(|ms| ms.is_finite() && *ms > 0.0 && *ms <= 50.0)
}

#[test]
fn the_gpu_bar_keeps_50_ms_and_refuses_missing_or_invalid_measurements() {
    assert!(gpu_work_within_budget(&[0.01, 49.9, 50.0]));
    for invalid in [
        vec![],
        vec![50.001],
        vec![0.0],
        vec![-1.0],
        vec![f32::NAN],
        vec![f32::INFINITY],
        vec![0.1, 50.001],
    ] {
        assert!(!gpu_work_within_budget(&invalid), "{invalid:?}");
    }
}
