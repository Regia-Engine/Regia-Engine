// SPDX-License-Identifier: MPL-2.0
//! The profiler's UI and Rendering modules (ADR-10212, `book/agents/profiler.md`) sampled from a
//! world that laid out, drew and rendered, headless on lavapipe:
//!
//! - UI: a laid-out tree and a `seeing.screenshot` (`target: "ui"`) capture give `nodes`,
//!   `layout_ms` (the frame profiler's `ui_layout` span of the same frame) and `draw_batches`.
//! - Rendering: offscreen frames with GPU timing on give `gpu_ms`, `passes`, `draws` and
//!   `pipeline_switches`, each equal to what the renderer reports for the same frame.
//!
//! Every value is compared with the counter it reads, not with a time bar. Without
//! `TIMESTAMP_QUERY` the GPU frame time and pass count are not checked, and the test says so.

use std::sync::OnceLock;

use crossbeam_channel::unbounded;
use regia::prelude::*;
use regia_agent::profiler_modules::{Module, sample, sample_from_json, sample_json};
use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_agent::{AgentInbox, AgentSettings};
use regia_core::profiling::FrameProfiler;
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RenderPlugin, RenderProfilePreset, RenderSettings, RuntimeRenderer,
};
use regia_ui::game_widgets::{LobbyChat, LobbyChatLine};
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt;

/// Frames drawn at most before the GPU timings read back (a stuck-readback guard).
const MAX_FRAMES: usize = 64;

/// The frame profiler, installed once as the process's subscriber so spans on every thread
/// (the executor's workers too) reach it.
fn profiler() -> &'static FrameProfiler {
    static PROFILER: OnceLock<FrameProfiler> = OnceLock::new();
    PROFILER.get_or_init(|| {
        let profiler = FrameProfiler::new();
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(profiler.clone()))
            .expect("no other subscriber in this test binary");
        profiler
    })
}

/// A call the dispatcher answers within one update.
fn call(app: &mut App, method: &str, params: Value) -> Value {
    let (inbox, requests) = unbounded();
    let (reply, responses) = unbounded();
    app.insert_resource(AgentInbox(requests));
    inbox
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply,
        })
        .expect("queue agent request");
    app.update();
    let response = responses.try_recv().expect("synchronous agent response");
    assert!(response.error.is_none(), "{method}: {:?}", response.error);
    response.result.expect("successful response")
}

#[test]
fn the_ui_module_reads_the_laid_out_and_drawn_tree() {
    let profiler = profiler();
    let project = regia_test_utils::unique_temp_dir("agent-profiler-ui-module");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        UiPlugin::code_only(),
        regia_agent::AgentPlugin,
    ))
    .insert_resource(AgentSettings {
        project_dir: Some(project.clone()),
    });
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    let root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let chat = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(400.0), Dimension::Points(200.0)],
                ..Default::default()
            }),
            LobbyChat {
                lines: vec![LobbyChatLine {
                    text: "ready".into(),
                    system: true,
                    ..Default::default()
                }],
                manual: true,
                ..Default::default()
            },
        ))
        .id();
    app.world_mut().entity_mut(root).add_child(chat);
    for _ in 0..3 {
        app.update();
    }
    // The capture draws the frame's UI quad list, which sets its batch count.
    let shot = call(
        &mut app,
        "seeing.screenshot",
        json!({ "target": "ui", "width": 480, "height": 270 }),
    );
    assert!(shot["png_base64"].is_string(), "a UI capture: {shot}");
    // The frame whose layout ran: closed, so its spans are the profiler's newest frame.
    app.update();
    profiler.end_frame();

    let world = app.world();
    let ui = sample(world, Module::Ui, Some(profiler));
    let walked = world.resource::<regia_ui::UiLayoutStats>().nodes_walked as f64;
    assert!(walked > 0.0, "layout walked the tree");
    assert_eq!(ui[0], Some(walked), "nodes: {ui:?}");
    let layout = profiler
        .last_frame()
        .into_iter()
        .find(|(name, _)| *name == "ui_layout")
        .map(|(_, d)| d.as_secs_f64() * 1000.0);
    assert!(
        layout.is_some(),
        "the frame has a ui_layout span: {:?}",
        profiler.last_frame()
    );
    assert_eq!(ui[1], layout, "layout_ms is the frame's ui_layout span: {ui:?}");
    let batches = world
        .resource::<regia_ui::SharedUiRenderer>()
        .lock()
        .batch_count() as f64;
    assert!(
        batches > 0.0,
        "the capture drew the chat panel in at least one batch"
    );
    assert_eq!(ui[2], Some(batches), "draw_batches: {ui:?}");
    // `profiler.counters` answers the same values.
    let answer = sample_json(world, Some(profiler));
    assert_eq!(sample_from_json(&answer, Module::Ui), ui, "{answer}");
    let _ = std::fs::remove_dir_all(&project);
}

fn scene() -> LabScene {
    let vertices = [
        LabVertex::from_pos_normal_uv([-8.0, 0.0, -8.0], [0.0, 1.0, 0.0], [0.0, 0.0]),
        LabVertex::from_pos_normal_uv([8.0, 0.0, -8.0], [0.0, 1.0, 0.0], [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([8.0, 0.0, 8.0], [0.0, 1.0, 0.0], [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([-8.0, 0.0, 8.0], [0.0, 1.0, 0.0], [0.0, 1.0]),
    ];
    LabScene {
        width: 96,
        height: 64,
        eye: [0.0, 1.6, 6.0],
        target: [0.0, 1.2, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.5,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.2, -0.85, -0.3], [1.0, 0.97, 0.9], 110_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: vec![LabMesh {
            vertices: vertices.to_vec(),
            indices: vec![0, 2, 1, 0, 3, 2],
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

#[test]
fn the_rendering_module_reads_the_renderers_frame() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    };
    let timestamps = device.capabilities.timestamp_query;
    let adapter = format!(
        "{} ({:?})",
        device.capabilities.adapter_name, device.capabilities.backend
    );
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    let mut world = World::new();
    world.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
    let post = PostSettings {
        auto_exposure: false,
        exposure_ev: 14.5,
        bloom: false,
        ..PostSettings::golden_deterministic()
    };
    let lab = scene();
    let quality = FrameQuality::from_profile(&world.resource::<RenderSettings>().profile);
    let mut frame = lab.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    frame.ibl = true;
    // GPU times read back a few frames late: draw until they arrive.
    for i in 0..MAX_FRAMES {
        renderer
            .render_offscreen(&device, &frame)
            .unwrap_or_else(|err| panic!("frame {i}: {err}"));
        if !timestamps || renderer.gpu_timings().frame_ms > 0.0 {
            break;
        }
    }
    world.insert_resource(device);
    world.insert_resource(RuntimeRenderer(renderer));

    let rendering = sample(&world, Module::Rendering, None);
    let renderer = &world.resource::<RuntimeRenderer>().0;
    let draws = renderer.draw_counts().total();
    assert!(draws.draws > 0, "the frame drew the floor");
    assert!(draws.pipeline_switches > 0, "the frame bound a pipeline");
    assert_eq!(rendering[2], Some(draws.draws as f64), "draws: {rendering:?}");
    assert_eq!(
        rendering[3],
        Some(draws.pipeline_switches as f64),
        "pipeline_switches: {rendering:?}"
    );
    let timings = renderer.gpu_timings();
    assert_eq!(
        rendering[0],
        Some(f64::from(timings.frame_ms)),
        "gpu_ms: {rendering:?}"
    );
    let timed = timings.passes().iter().filter(|(_, ms)| *ms > 0.0).count();
    assert_eq!(rendering[1], Some(timed as f64), "passes: {rendering:?}");
    if timestamps {
        assert!(
            timings.frame_ms > 0.0,
            "GPU timing was on: no frame time after {MAX_FRAMES} frames"
        );
        assert!(timed > 0, "GPU timing was on: no timed pass");
    } else {
        eprintln!(
            "SKIPPED, NOT CHECKED: {adapter} has no TIMESTAMP_QUERY; gpu_ms and passes read 0. Run this \
             test on a timestamp adapter (lavapipe, a desktop card)."
        );
    }
    // `profiler.counters` answers the same values.
    let answer = sample_json(&world, None);
    assert_eq!(
        sample_from_json(&answer, Module::Rendering),
        rendering,
        "{answer}"
    );
}
