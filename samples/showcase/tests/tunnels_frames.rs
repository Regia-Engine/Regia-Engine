// SPDX-License-Identifier: MIT-0
//! The tunnels scene's frame job (ADR-8825, plan D8): each view of a view pair (`tube_<pair>` inside a sealed
//! tube, `outdoor_<pair>` on the plain right above) is picked with `tunnels.view`, filmed with a headless
//! `render.out_start` job, and timed with `play.hitch_report` during the job (its `gpu_passes` are the last
//! frame's GPU pass times; `render_ms` of the job is wall time and is not a GPU number). The test also reads the
//! renderer's GPU timings every frame of the job and reports the per-pass medians.
//!
//! Lavapipe by default (a small size, a few frames): the test checks the job runs end to end and both views
//! draw; it asserts no time. The D8 bars are measured on a device with the same test:
//!
//! ```text
//! REGIA_TUNNELS_PROFILE=Deck REGIA_TUNNELS_SIZE=1280x800 REGIA_TUNNELS_FRAMES=240 \
//!   REGIA_TUNNELS_REPORT=/tmp/tunnels-deck.json cargo test --release -p showcase --test tunnels_frames -- --nocapture
//! ```
//!
//! `REGIA_TUNNELS_PAIR` picks the pair (`west` by default), `REGIA_TUNNELS_HITCH_S` the hitch window (seconds).
//! `REGIA_TUNNELS_PROFILE` takes a preset row or a tier by name (`VeryLow`, ADR-8844), and `REGIA_TUNNELS_SCENE` a
//! copy of `tunnels_scene/` for a test binary run away from the source tree (the Deck, the N150, a phone).
//! `REGIA_TUNNELS_MASKED=0|1` switches the CPU masked occlusion cull off or on (ADR-10072; unset: the profile's
//! column), so one binary measures both; each view's row reports `masked_occlusion` (`render.get_occlusion` `masked`).
//!
//! Profiling knobs (ADR-10126), all off by default: `REGIA_TUNNELS_CALLS` and `REGIA_TUNNELS_AFTER` are JSON
//! arrays of `[method, params]` agent calls (or `@<file>` holding one) made after `tunnels.view` and after the
//! job, their answers reported as `calls` and `after`; `REGIA_TUNNELS_VIEWS` (comma-separated view names) films
//! those views instead of a pair; `REGIA_TUNNELS_KEEP` keeps each view's first and last frame as PNGs under
//! `<dir>/<view>/`; `REGIA_TUNNELS_TWEAK` (`field=value;...`, see `tweak_profile`) overrides render profile
//! columns in the running app, to split a pass's cost on a device without a rebuild (a tweaked run is a
//! diagnostic, never a tier's number); `REGIA_TUNNELS_TERRAIN_VIEW` sets a terrain debug view by number (the
//! cost-study views too). Every row also reports `update_ms_p50`, the wall time between app updates during the job
//! (the CPU side of a frame, the GPU wait included; a headless job has no vsync).
//!
//! The draw path is the showcase's default, the GPU-driven one (instanced indirect batches, `Options::gpu_driven`);
//! `REGIA_TUNNELS_GPU_DRIVEN=0` films on the CPU path (one draw per instance, `showcase --cpu-draw`), which is what
//! ADR-8873's rows were measured on (the test harness's default; ADR-10158). Every row reports `gpu_driven` and
//! `interior` (`render.stats` after the job: what the portal cull left of the outdoors in the filmed frame).
//!
//! View-entry knobs (ADR-10707), all off by default: `REGIA_TUNNELS_SERIES=1` adds every timed frame of the app to the
//! row (`series`: wall time, GPU frame and pass times, app update gaps, scatter streaming per frame);
//! `REGIA_TUNNELS_WARMUP` / `REGIA_TUNNELS_SETTLE` set the job's `warmup_frames` (4, ADR-8873's method) and
//! `settle_frames`; `REGIA_TUNNELS_EXTRA` (a JSON object) adds `render.out_start` params such as `writers` and
//! `png_compression`; `REGIA_TUNNELS_OFFSCREEN_WARM=1` runs the offscreen pipeline warm before the job; and
//! `REGIA_TUNNELS_ENTRY_FROM=<view>` films that view first and then the named view in the same app, so the row is
//! the frames after a view change in a running app instead of the app's first view.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{JobSpec, run_with};
use serde_json::{Value, json};

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// A whole number from the environment; a value that is not one panics (a typo must not pass as a measurement).
fn env_u64(key: &str) -> Option<u64> {
    env(key).map(|v| {
        v.parse()
            .unwrap_or_else(|_| panic!("{key}: `{v}` is not a whole number"))
    })
}

/// The tunnels scene: `REGIA_TUNNELS_SCENE` (a copy of `tunnels_scene/` next to a test binary run on a device),
/// else the sample's own directory.
fn scene_dir() -> std::path::PathBuf {
    env("REGIA_TUNNELS_SCENE").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("tunnels_scene"),
        std::path::PathBuf::from,
    )
}

fn size() -> (u32, u32) {
    env("REGIA_TUNNELS_SIZE")
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((320, 180))
}

/// The draw path of the job: the showcase's default (GPU-driven) unless `REGIA_TUNNELS_GPU_DRIVEN=0`.
fn gpu_driven() -> bool {
    env("REGIA_TUNNELS_GPU_DRIVEN").is_none_or(|v| v != "0")
}

/// One frame's GPU timings: the frame time, the node passes and the terrain nodes drawn.
struct Frame {
    frame_ms: f32,
    passes: Vec<(&'static str, f32)>,
    terrain_nodes: u32,
    /// Nodes the terrain drew for the camera (after the frustum and portal culls), and how many of them on
    /// the dense cliff grid.
    camera_nodes: u32,
    dense_nodes: u32,
    /// Wall milliseconds from the app's first update to this frame (`REGIA_TUNNELS_SERIES`).
    at_ms: f32,
    /// Scatter streaming since the previous timed frame (`ScatterStreamStats`, summed over the app updates):
    /// tiles placed, of them on the app thread, background placements queued, and seats recomputed.
    scatter: [u32; 4],
    /// `REGIA_TUNNELS_SPANS`: CPU span time since the previous timed frame, µs per span name, on the app
    /// thread and on every other thread (the frame profiler's split).
    spans: [BTreeMap<&'static str, u64>; 2],
}

/// Per-frame GPU timings of the job, deduplicated by the renderer's frame id.
#[derive(Default)]
struct Samples {
    seen: Option<u64>,
    frames: Vec<Frame>,
    /// Geometry is available on submission even when GPU timestamps are unavailable.
    rendered_index: u64,
    visible_tube_meshes: Vec<usize>,
    /// When the last app update ended, and the wall time between updates (ms), newest last.
    last_update: Option<std::time::Instant>,
    update_ms: Vec<f32>,
    /// When the first app update ran.
    first: Option<std::time::Instant>,
    /// Scatter streaming summed since the last timed frame (see `Frame::scatter`).
    scatter: [u32; 4],
    /// Span time summed since the last timed frame (see `Frame::spans`).
    spans: [BTreeMap<&'static str, u64>; 2],
}

/// `REGIA_TUNNELS_SPANS=1` (ADR-10707): the process's frame profiler fed by a `tracing` subscriber, as
/// `DefaultPlugins` installs it in a game (the headless test app has none, so `profiler.frame` answers
/// `no_profiler` there). Installed once per process; `None` when the knob is off.
fn span_profiler() -> Option<regia_core::profiling::FrameProfiler> {
    static INSTALLED: std::sync::OnceLock<Option<regia_core::profiling::FrameProfiler>> =
        std::sync::OnceLock::new();
    INSTALLED
        .get_or_init(|| {
            if !env("REGIA_TUNNELS_SPANS").is_some_and(|v| v != "0") {
                return None;
            }
            let profiler = regia::frame_profiler();
            // The default filter: `info` keeps the engine's spans (a `warn` filter drops them before the profiler).
            let config = regia_core::log::LogConfig {
                panic_hook: false,
                profiler: Some(profiler.clone()),
                ..Default::default()
            };
            // The guard flushes no file (no file sink); leaking it keeps the subscriber for the process.
            let guard = regia_core::log::init(config).expect("log subscriber with the frame profiler");
            std::mem::forget(guard);
            regia_core::profiling::mark_main_thread();
            Some(profiler)
        })
        .clone()
}

/// Agent calls from the environment: a JSON array of `[method, params]` pairs, or `@<file>` holding one.
fn env_calls(key: &str) -> Vec<(String, Value)> {
    let Some(text) = env(key) else {
        return Vec::new();
    };
    let text = match text.strip_prefix('@') {
        Some(file) => std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{key}: {file}: {e}")),
        None => text,
    };
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{key}: {e}"))
}

/// Frames of a view that the view-entry hitch bar reads (ADR-10707): the first 300 after the view is picked, about
/// 10 s at the N150's 30 fps bar.
const ENTRY_FRAMES: usize = 300;
/// Window of the entry bar's worst stretch, frames (1 s at 30 fps).
const ENTRY_WINDOW: usize = 30;

/// More `render.out_start` params for the job (ADR-10707): `REGIA_TUNNELS_SETTLE` as `settle_frames`, and
/// `REGIA_TUNNELS_EXTRA`, a JSON object merged over them (`{"writers": 1, "png_compression": "fast"}`: the job's own
/// CPU draw, which shares the N150's power budget with its GPU).
fn job_extra() -> Value {
    let mut extra = serde_json::Map::new();
    if let Some(n) = env_u64("REGIA_TUNNELS_SETTLE") {
        extra.insert("settle_frames".into(), json!(n));
    }
    if let Some(text) = env("REGIA_TUNNELS_EXTRA") {
        let more: serde_json::Map<String, Value> =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("REGIA_TUNNELS_EXTRA: {e}"));
        extra.extend(more);
    }
    if extra.is_empty() {
        Value::Null
    } else {
        Value::Object(extra)
    }
}

/// The view-entry numbers of a job's GPU frame times, oldest first (ADR-10707): the p50 of the first
/// [`ENTRY_FRAMES`], the worst p50 of any [`ENTRY_WINDOW`]-frame stretch in them, and the p50 of the frames after
/// them (the settled view, `null` for a job of at most [`ENTRY_FRAMES`] frames).
fn view_entry(frames_ms: &[f32]) -> Value {
    let entry = &frames_ms[..frames_ms.len().min(ENTRY_FRAMES)];
    let worst_window = entry
        .chunks(ENTRY_WINDOW)
        .filter(|w| w.len() == ENTRY_WINDOW)
        .filter_map(|w| median(w.to_vec()))
        .reduce(f32::max);
    json!({
        "entry_frames": entry.len(),
        "entry_p50_ms": median(entry.to_vec()),
        "entry_worst_window_p50_ms": worst_window,
        "settled_frames": frames_ms.len().saturating_sub(ENTRY_FRAMES),
        "settled_p50_ms": median(frames_ms.get(ENTRY_FRAMES..).unwrap_or_default().to_vec()),
    })
}

fn median(mut v: Vec<f32>) -> Option<f32> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f32::total_cmp);
    Some(v[v.len() / 2])
}

/// Applies `REGIA_TUNNELS_TWEAK` (`field=value;field=value`) to a render profile: the columns a frame-cost
/// split needs. An unknown field or value panics (a typo must not pass as a measurement).
fn tweak_profile(profile: &mut regia_render::RenderProfile, tweaks: &str) {
    for tweak in tweaks.split(';').map(str::trim).filter(|t| !t.is_empty()) {
        let (field, value) = tweak
            .split_once('=')
            .unwrap_or_else(|| panic!("tweak `{tweak}`: field=value"));
        let bad = || -> ! { panic!("tweak `{tweak}`: bad value") };
        let flag = || match value {
            "1" | "true" | "on" => true,
            "0" | "false" | "off" => false,
            _ => bad(),
        };
        let int = || value.parse::<u32>().unwrap_or_else(|_| bad());
        let real = || value.parse::<f32>().unwrap_or_else(|_| bad());
        match field {
            "render_scale" => profile.render_scale = real(),
            "lod_at_render_height" => profile.lod_at_render_height = flag(),
            "depth_prepass" => profile.depth_prepass = flag(),
            "csm_cascade_count" => profile.csm_cascade_count = int(),
            "csm_resolution" => profile.csm_resolution = int(),
            "local_shadow_max_lights" => profile.local_shadow_max_lights = int(),
            "local_shadow_atlas_size" => profile.local_shadow_atlas_size = int(),
            "paged_sun_shadows" => profile.paged_sun_shadows = flag(),
            "contact_shadows" => profile.contact_shadows = flag(),
            "bloom" => profile.bloom = flag(),
            "gpu_driven" => profile.gpu_driven = flag(),
            "depth_velocity" => profile.depth_velocity = flag(),
            "max_lights_per_cluster" => profile.max_lights_per_cluster = int(),
            "max_visible_lights" => profile.max_visible_lights = int(),
            "mesh_lod_bias" => profile.mesh_lod_bias = real(),
            "mesh_lod_distance_scale" => profile.mesh_lod_distance_scale = real(),
            "terrain_far_layers_m" => profile.terrain_budget.far_layers_m = int(),
            "terrain_vertex_normal_m" => profile.terrain_budget.vertex_normal_m = int(),
            "terrain_hw_filtered_normals" => profile.terrain_budget.hw_filtered_normals = flag(),
            "terrain_anisotropy" => profile.terrain_budget.anisotropy = int() as u8,
            "ssao" => {
                profile.ssao = match value {
                    "off" => regia_render::SsaoMode::Off,
                    "half" => regia_render::SsaoMode::HalfRes,
                    _ => bad(),
                }
            }
            "shadow_filter" => {
                profile.shadow_filter = match value {
                    "hardware2x2" => regia_render::ShadowFilter::Hardware2x2,
                    "pcf3x3" => regia_render::ShadowFilter::Pcf3x3,
                    "pcf" => regia_render::ShadowFilter::Pcf,
                    _ => bad(),
                }
            }
            "forward_lite" => {
                profile.forward_lite =
                    regia_render::forward_lite::ForwardLite::from_name(value).unwrap_or_else(|| bad());
            }
            _ => panic!("tweak `{tweak}`: unknown field"),
        }
    }
}

fn render_view(id: u32, view: &str, frames: u64) -> Value {
    let (width, height) = size();
    // A preset row or a quality-ladder tier by name (`VeryLow`, `Medium`; ADR-8844), as `--render-profile`.
    let profile = env("REGIA_TUNNELS_PROFILE").map(|name| {
        regia_render::ProfileName::parse(&name).unwrap_or_else(|| panic!("unknown profile {name}"))
    });
    let hitch_s: f64 = env("REGIA_TUNNELS_HITCH_S")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1.0);
    // `REGIA_TUNNELS_ENTRY_FROM=<view>` (ADR-10707): film that view first, then pick `view` in the same app and
    // film it, so the row times the frames after a view change in a running app (the first view's frames are in
    // the series only). Without it the view is the app's first.
    let entry_from = env("REGIA_TUNNELS_ENTRY_FROM");
    let first_view = entry_from.clone().unwrap_or_else(|| view.to_string());
    let mut calls = vec![
        ("tunnels.state".into(), json!({})),
        ("tunnels.view".into(), json!({ "name": first_view })),
    ];
    // `REGIA_TUNNELS_MASKED=0|1` sets the CPU masked occlusion column for an A/B on one binary (ADR-10072); unset,
    // the profile's own column.
    if let Some(masked) = env("REGIA_TUNNELS_MASKED") {
        calls.push(("render.set_occlusion".into(), json!({ "masked": masked == "1" })));
    }
    calls.extend(env_calls("REGIA_TUNNELS_CALLS"));
    // `render.stats` after the job: what the portal cull left of the outdoors in the filmed frame (`interior`).
    let mut after = vec![
        ("tunnels.state".into(), json!({})),
        ("render.stats".into(), json!({})),
    ];
    after.extend(env_calls("REGIA_TUNNELS_AFTER"));
    let spec = JobSpec {
        width,
        height,
        frames,
        keep: env("REGIA_TUNNELS_KEEP").map(|dir| Path::new(&dir).join(view)),
        // ADR-8873's method: 4 small warm-up frames. `REGIA_TUNNELS_WARMUP` / `REGIA_TUNNELS_SETTLE` change them
        // (profiling the view-entry hitch, ADR-10707).
        warmup_frames: env_u64("REGIA_TUNNELS_WARMUP").unwrap_or(4),
        extra: job_extra(),
        offscreen_warm: env("REGIA_TUNNELS_OFFSCREEN_WARM").is_some_and(|v| v != "0"),
        repeat: if entry_from.is_some() { 2 } else { 1 },
        between: vec![("tunnels.view".into(), json!({ "name": view }))],
        // The film look (auto exposure): the plain look's fixed EV 14.5 is a daylight exposure.
        plain: false,
        profile: profile.map(regia_render::ProfileName::preset),
        tier: profile.and_then(regia_render::ProfileName::tier),
        scene: Some(scene_dir()),
        gpu_driven: gpu_driven(),
        place_camera: false,
        calls,
        during: vec![
            (
                "play.hitch_report".into(),
                json!({ "seconds": hitch_s, "warmup_s": 0.5, "timeout_ms": 1_800_000 }),
            ),
            // What the masked cull did on the last frame (ADR-10072).
            ("render.get_occlusion".into(), json!({})),
        ],
        after,
        ..JobSpec::default()
    };
    let samples = Arc::new(Mutex::new(Samples::default()));
    let sink = Arc::clone(&samples);
    let tweaks = env("REGIA_TUNNELS_TWEAK");
    // A terrain debug view by number, the cost-study views included (78-92 and 98 switch one term of the
    // terrain surface off; the agent's `terrain.set_debug_view` takes the listed looks only).
    let terrain_view: Option<u32> =
        env("REGIA_TUNNELS_TERRAIN_VIEW").map(|v| v.parse().expect("a view number"));
    let spans = span_profiler();
    let outcome = run_with(id, &spec, move |app| {
        if let Some(profiler) = &spans {
            if !app.world().contains_resource::<regia_telemetry::SpanProfiler>() {
                app.insert_resource(regia_telemetry::SpanProfiler(profiler.clone()));
            }
            // The app update that just ran is one profiler frame (`DefaultPlugins` ends it in `Last`).
            profiler.end_frame();
            let (frame, background) = profiler.last_frame_split();
            let mut s = sink.lock().expect("samples");
            for (side, list) in [frame, background].into_iter().enumerate() {
                for (name, time) in list {
                    *s.spans[side].entry(name).or_default() += time.as_micros() as u64;
                }
            }
        }
        if let Some(view) = terrain_view
            && let Some(control) = app
                .world()
                .get_resource::<regia_terrain::TerrainDebugViewControl>()
            && control.0.get() != view
        {
            control.0.set(view);
        }
        if let Some(tweaks) = &tweaks
            && let Some(mut settings) = app.world_mut().get_resource_mut::<regia_render::RenderSettings>()
        {
            let mut profile = settings.profile.clone();
            tweak_profile(&mut profile, tweaks);
            // Written only when it differs, so the settings' change detection fires once.
            if profile != settings.profile {
                settings.profile = profile;
            }
        }
        let world = app.world();
        let Some(renderer) = world.get_resource::<regia_render::RuntimeRenderer>() else {
            return;
        };
        let timings = renderer.0.gpu_timings();
        let mut s = sink.lock().expect("samples");
        let now = std::time::Instant::now();
        let first = *s.first.get_or_insert(now);
        if let Some(scatter) = world.get_resource::<regia_terrain::RuntimeScatter>() {
            let (st, fs) = (&scatter.last_stream, &scatter.last_frame);
            let add = [
                st.placed_tiles,
                st.sync_tiles + st.replaced_tiles,
                st.queued_tiles,
                fs.seat_computed,
            ];
            for (sum, n) in s.scatter.iter_mut().zip(add) {
                *sum += n;
            }
        }
        if let Some(last) = s.last_update.replace(now) {
            s.update_ms.push(now.duration_since(last).as_secs_f32() * 1000.0);
        }
        let rendered_index = renderer.0.frame_index();
        if rendered_index != s.rendered_index {
            s.rendered_index = rendered_index;
            let visible = world
                .get_resource::<regia_render::ExtractedFrame>()
                .map_or(0, |frame| {
                    frame
                        .meshes
                        .iter()
                        .filter(|draw| {
                            draw.lod_key & regia_render::SHADOW_LOD_MESH_TAG == 0
                                && world
                                    .get::<regia_render::viscells::VisCell>(draw.entity)
                                    .is_some()
                        })
                        .count()
                });
            s.visible_tube_meshes.push(visible);
        }
        if timings.frame_id.is_none() || timings.frame_id == s.seen {
            return;
        }
        s.seen = timings.frame_id;
        let nodes = timings.node_passes().iter().map(|p| (p.pass, p.ms)).collect();
        let (selected, camera, dense) = world
            .get_resource::<showcase::app::TerrainStatsHandle>()
            .map_or((0, 0, 0), |h| {
                (h.0.selected_nodes(), h.0.camera_nodes(), h.0.dense_nodes())
            });
        let scatter = std::mem::take(&mut s.scatter);
        let spans = std::mem::take(&mut s.spans);
        s.frames.push(Frame {
            frame_ms: timings.frame_ms,
            passes: nodes,
            terrain_nodes: selected,
            camera_nodes: camera,
            dense_nodes: dense,
            at_ms: now.duration_since(first).as_secs_f32() * 1000.0,
            scatter,
            spans,
        });
    });

    let stats = outcome.stats.clone().expect("stats");
    assert!(stats.tunnels, "the tunnels are armed in the running app");
    assert!(stats.tunnel_meshes > 0 && stats.tunnel_lights > 0, "{stats:?}");
    let state = &outcome.before[0];
    assert_eq!(state["armed"], json!(true), "{state}");
    assert_eq!(state["lattice_cut"], json!(true), "{state}");
    assert_eq!(
        outcome.before[1]["view"],
        json!(first_view),
        "{}",
        outcome.before[1]
    );
    assert_eq!(outcome.reports[0]["playing"], json!(view));
    assert!(
        outcome.distinct_pixel_values > 16,
        "{view}: the first frame draws a scene ({} pixel values)",
        outcome.distinct_pixel_values
    );
    let hitch = &outcome.during[0];
    assert!(hitch.get("gpu").is_some(), "{view}: hitch report {hitch}");
    // The filmed frame culls the outdoors as a window frame does (ADR-8413, ADR-10158): where the portal walk
    // restricts the view (the eye in a tube), the terrain draw holds that list, and with no mouth in view it draws
    // no node. Before ADR-10158 a headless job never handed the list over and a tube view drew the whole terrain.
    let interior = &outcome.reports[1]["interior"];
    let sealed = interior["restricted"] == json!(true);
    assert_eq!(
        interior["terrain"]["restricted"],
        json!(sealed),
        "{view}: the terrain draw follows the frame's outdoor portal list: {interior}"
    );
    if view.starts_with("tube_") {
        assert!(sealed, "{view}: the eye is inside a cell: {interior}");
    }
    if sealed && interior["frusta"] == json!(0) {
        assert_eq!(
            interior["terrain"]["nodes_drawn"],
            json!(0),
            "{view}: no mouth in view, no terrain node drawn: {interior}"
        );
    }

    // The job's own frames: the last `frames` samples.
    let s = samples.lock().expect("samples");
    let job: Vec<_> = s.frames.iter().rev().take(frames as usize).collect();
    let geometry = s.visible_tube_meshes.iter().rev().take(frames as usize);
    let visible_tube_meshes_min = geometry.clone().copied().min();
    if view.starts_with("tube_") {
        assert_eq!(geometry.len() as u64, frames, "{view}: missing rendered frames");
        assert!(
            visible_tube_meshes_min.is_some_and(|count| count > 0),
            "{view}: every tube frame must retain tube geometry for the color pass, not only sky"
        );
    }
    let mut passes: BTreeMap<&str, Vec<f32>> = BTreeMap::new();
    for frame in &job {
        for (pass, ms) in &frame.passes {
            passes.entry(pass).or_default().push(*ms);
        }
    }
    let pass_p50: BTreeMap<&str, f32> = passes
        .into_iter()
        .filter_map(|(k, v)| median(v).map(|m| (k, m)))
        .collect();
    let frame_p50 = median(job.iter().map(|f| f.frame_ms).filter(|ms| *ms > 0.0).collect());
    // `job` runs newest first; the view-entry numbers read the frames in order.
    let in_order: Vec<f32> = job
        .iter()
        .rev()
        .map(|f| f.frame_ms)
        .filter(|ms| *ms > 0.0)
        .collect();
    let nodes_p50 = median(job.iter().map(|f| f.terrain_nodes as f32).collect());
    let camera_p50 = median(job.iter().map(|f| f.camera_nodes as f32).collect());
    let dense_p50 = median(job.iter().map(|f| f.dense_nodes as f32).collect());
    let update_p50 = median(s.update_ms.iter().rev().take(frames as usize).copied().collect());
    let render_ms = outcome.manifests.last().and_then(|m| m.get("render_ms").cloned());
    // `REGIA_TUNNELS_SERIES=1`: every timed frame of the app (warm-up and an entry view's frames too), so the
    // first seconds of a view can be read frame by frame (ADR-10707). `job_from` is the index of the job's first.
    let series = env("REGIA_TUNNELS_SERIES").is_some_and(|v| v != "0").then(|| {
        let mut by_pass: BTreeMap<&str, Vec<f32>> = BTreeMap::new();
        for (i, frame) in s.frames.iter().enumerate() {
            for (pass, ms) in &frame.passes {
                by_pass.entry(pass).or_insert_with(|| vec![0.0; s.frames.len()])[i] = *ms;
            }
        }
        json!({
            "job_from": s.frames.len().saturating_sub(job.len()),
            "at_ms": s.frames.iter().map(|f| f.at_ms).collect::<Vec<_>>(),
            "frame_ms": s.frames.iter().map(|f| f.frame_ms).collect::<Vec<_>>(),
            "pass_ms": by_pass,
            "update_ms": s.update_ms,
            // Per timed frame: [tiles placed, placed on the app thread, queued, seats recomputed].
            "scatter_stream": s.frames.iter().map(|f| f.scatter).collect::<Vec<_>>(),
            // `REGIA_TUNNELS_SPANS`: per timed frame, the eight costliest spans (µs) on the app thread and elsewhere.
            "spans": s.frames.iter().map(|f| f.spans.each_ref().map(|side| {
                let mut top: Vec<(&str, u64)> = side.iter().map(|(k, v)| (*k, *v)).collect();
                top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                top.truncate(8);
                top
            })).collect::<Vec<_>>(),
        })
    });
    let row = json!({
        "view": view,
        "size": [width, height],
        "profile": env("REGIA_TUNNELS_PROFILE"),
        "tweak": env("REGIA_TUNNELS_TWEAK"),
        "gpu_driven": gpu_driven(),
        "entry_from": entry_from,
        "warmup_frames": spec.warmup_frames,
        "settle_frames": spec.extra.get("settle_frames"),
        "job_extra": spec.extra,
        "offscreen_warm": spec.offscreen_warm,
        "terrain_view": env("REGIA_TUNNELS_TERRAIN_VIEW"),
        "frames": frames,
        "gpu_frames_timed": job.len(),
        "gpu_frame_ms_p50": frame_p50,
        "visible_tube_meshes_min": visible_tube_meshes_min,
        "view_entry": view_entry(&in_order),
        "gpu_pass_ms_p50": pass_p50,
        "terrain_nodes_p50": nodes_p50,
        "terrain_camera_nodes_p50": camera_p50,
        "terrain_dense_nodes_p50": dense_p50,
        "update_ms_p50": update_p50,
        "tunnels_state": state,
        "calls": outcome.before.get(2..).unwrap_or_default(),
        "interior": interior,
        "after": outcome.reports.get(2..).unwrap_or_default(),
        "hitch_report": { "gpu": hitch["gpu"], "gpu_passes": hitch["gpu_passes"], "bound": hitch["bound"] },
        "scatter_instances": stats.scatter_instances,
        "tunnel_meshes": stats.tunnel_meshes,
        "tunnel_lights": stats.tunnel_lights,
        "render_ms_wall": render_ms,
        // The process's peak resident memory (the N150 bar's RAM) and the renderer's GPU memory estimate (VRAM).
        "process_peak_rss_bytes": regia_render::process_peak_rss_bytes(),
        "memory_budget": outcome.memory,
        // The CPU masked occlusion column and its last frame (occluders, tested, culled, CPU microseconds).
        "masked_occlusion": outcome.during.get(1).map(|occlusion| occlusion["masked"].clone()),
        "series": series,
    });
    eprintln!("tunnels_frames {view}: {row}");
    // The perf-budget rows `tunnels_{tube,outdoor}_frame_gpu.*` read these (ADR-8873); no line without GPU timings.
    if let (Some(kind), Some(ms)) = (view.split('_').next(), frame_p50) {
        println!("perf-frame tunnels_{kind}_frame_gpu: {ms:.4} ms");
    }
    row
}

/// The view-entry numbers read the first [`ENTRY_FRAMES`] in order, their worst whole window, and the rest.
#[test]
fn view_entry_reads_the_first_frames_their_worst_window_and_the_settled_rest() {
    // 60 slow frames (50 ms), 240 at 20 ms, then 100 settled frames at 22 ms.
    let mut frames = vec![50.0f32; 60];
    frames.extend(std::iter::repeat_n(20.0, 240));
    frames.extend(std::iter::repeat_n(22.0, 100));
    let v = view_entry(&frames);
    assert_eq!(v["entry_frames"], json!(300));
    assert_eq!(v["entry_p50_ms"], json!(20.0));
    assert_eq!(v["entry_worst_window_p50_ms"], json!(50.0));
    assert_eq!(v["settled_frames"], json!(100));
    assert_eq!(v["settled_p50_ms"], json!(22.0));
    // A short job: no settled frames, and a partial window does not count.
    let v = view_entry(&[10.0; 45]);
    assert_eq!(v["entry_frames"], json!(45));
    assert_eq!(v["entry_worst_window_p50_ms"], json!(10.0));
    assert_eq!(v["settled_p50_ms"], Value::Null);
    assert_eq!(view_entry(&[])["entry_worst_window_p50_ms"], Value::Null);
}

#[test]
fn tube_and_outdoor_views_render_with_pass_times() {
    if regia_render::RenderDevice::headless().is_err() {
        eprintln!("skipped: no headless device");
        return;
    }
    let pair = env("REGIA_TUNNELS_PAIR").unwrap_or_else(|| "west".into());
    let frames: u64 = env("REGIA_TUNNELS_FRAMES")
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);
    if let Some(views) = env("REGIA_TUNNELS_VIEWS") {
        // A profiling run: the named views only, no pair ratio.
        let rows: Vec<Value> = views
            .split(',')
            .enumerate()
            .map(|(i, view)| render_view(10 + i as u32, view.trim(), frames))
            .collect();
        let report = json!({ "views": rows });
        eprintln!("tunnels_frames report: {report}");
        if let Some(path) = env("REGIA_TUNNELS_REPORT") {
            let text = serde_json::to_string_pretty(&report).expect("json");
            showcase::write_atomic(Path::new(&path), text.as_bytes()).expect("report written");
        }
        return;
    }
    let tube = render_view(1, &format!("tube_{pair}"), frames);
    let outdoor = render_view(2, &format!("outdoor_{pair}"), frames);
    let ratio = match (
        tube["gpu_frame_ms_p50"].as_f64(),
        outdoor["gpu_frame_ms_p50"].as_f64(),
    ) {
        (Some(t), Some(o)) if o > 0.0 => Some(t / o),
        _ => None,
    };
    let report = json!({
        "pair": pair,
        "tube": tube,
        "outdoor": outdoor,
        "interior_over_outdoor": ratio,
        "bar": "D8: interior frame <= outdoors (ratio <= 1.0) on the Deck preset",
    });
    eprintln!("tunnels_frames report: {report}");
    if let Some(path) = env("REGIA_TUNNELS_REPORT") {
        let text = serde_json::to_string_pretty(&report).expect("json");
        showcase::write_atomic(Path::new(&path), text.as_bytes()).expect("report written");
    }
}
