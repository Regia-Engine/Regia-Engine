// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for KI-TL-027 through KI-TL-030 (work item `v09-ki-tools-diag`, ADR-11556).
//!
//! Covers:
//! - KI-TL-027: depth-tested runtime screenshot overlays, convex hull geometry + labels, and the
//!   `ui` target's `safe_area` inset parameter.
//! - KI-TL-028: documented log-triage overlap policy (`reject` / `split`) and explicit frame
//!   percentile basis labels (`summary_percentiles` vs `frames`).
//! - KI-TL-029: `diagnostics.report_sources` payload validation and upload authorization.
//! - KI-TL-030: trace-mode budgets loaded from `perf-gate.toml` data and one shared percentile
//!   definition between summary and trace modes.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, unbounded};
use regia_agent::protocol::{Request, Response};
use regia_agent::seeing_marks::{LABEL_BACKING, LABEL_COLOR};
use regia_agent::seeing_overlays::COLLIDER_COLOR;
use regia_agent::server::Inbound;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_crash::CrashReporter;
use regia_physics::{Collider, ColliderShape};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, FrameQuality,
    LabVertex, MeshRenderer, PostSettings, RenderDevice, RenderPlugin, RenderProfilePreset, RenderSettings,
    SsaoMode,
};
use regia_scene::components::Name;
use regia_scene::{GlobalTransform, Transform};
use regia_test_utils::{TempDir, write_atomic};
use regia_ui::prelude::*;
use regia_ui::style::{Align, FlexDirection, JustifyContent};
use serde_json::{Value, json};

static GPU_LOCK: Mutex<()> = Mutex::new(());
static CACHE_DIR_LOCK: Mutex<()> = Mutex::new(());

struct CacheDirGuard {
    previous: Option<PathBuf>,
}

impl CacheDirGuard {
    fn set(dir: PathBuf) -> Self {
        let previous = regia_render::pipeline_cache::directory();
        regia_render::pipeline_cache::set_directory(Some(dir));
        Self { previous }
    }
}

impl Drop for CacheDirGuard {
    fn drop(&mut self) {
        regia_render::pipeline_cache::set_directory(self.previous.take());
    }
}

struct AgentHarness {
    app: App,
    send: Sender<Inbound>,
    reply: Sender<Response>,
    replies: Receiver<Response>,
}

impl AgentHarness {
    fn from_app(mut app: App, project: &TempDir) -> Self {
        app.insert_resource(AgentSettings {
            project_dir: Some(project.path().to_owned()),
        })
        .add_plugins(AgentPlugin);
        app.finish_plugins();
        let (send, recv) = unbounded();
        app.insert_resource(AgentInbox(recv));
        app.update();
        let (reply, replies) = unbounded();
        Self {
            app,
            send,
            reply,
            replies,
        }
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Response {
        self.send
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply: self.reply.clone(),
            })
            .expect("send inbound");
        for _ in 0..4 {
            self.app.update();
            if let Ok(answer) = self.replies.try_recv() {
                return answer;
            }
        }
        panic!("{method}: dispatcher did not answer within fixed steps");
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let answer = self.dispatch(method, params);
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
        answer.result.expect("result")
    }

    fn call_err(&mut self, method: &str, params: Value) -> regia_agent::protocol::RpcError {
        let answer = self.dispatch(method, params);
        answer
            .error
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {:?}", answer.result))
    }
}

fn deterministic_settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.depth_prepass = false;
    settings
}

fn quad(half_w: f32, half_h: f32, color: [f32; 4]) -> (Arc<CpuMesh>, Arc<CpuMaterial>) {
    let n = [0.0, 0.0, 1.0];
    let mesh = Arc::new(CpuMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-half_w, -half_h, 0.0], n, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([half_w, -half_h, 0.0], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([half_w, half_h, 0.0], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([-half_w, half_h, 0.0], n, [0.0, 1.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    });
    let material = Arc::new(CpuMaterial {
        base_color: color,
        roughness: 0.6,
        metallic: 0.0,
        ..CpuMaterial::default()
    });
    (mesh, material)
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a' + 26),
            b'0'..=b'9' => u32::from(c - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

fn decode_png(shot: &Value, expected_w: u32, expected_h: u32) -> Vec<u8> {
    let png = base64_decode(shot["png_base64"].as_str().expect("png_base64")).expect("base64");
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("size")];
    let info = reader.next_frame(&mut buf).expect("frame");
    buf.truncate(info.buffer_size());
    assert_eq!(buf.len(), (expected_w * expected_h * 4) as usize);
    buf
}

fn pixel(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * w + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

fn new_color_pixels_in_x(
    with: &[u8],
    without: &[u8],
    w: u32,
    x_range: std::ops::Range<u32>,
    color: [u8; 4],
) -> usize {
    let mut count = 0;
    for (idx, (p, q)) in with
        .as_chunks::<4>()
        .0
        .iter()
        .zip(without.as_chunks::<4>().0.iter())
        .enumerate()
    {
        let x = idx as u32 % w;
        if x_range.contains(&x) && *p == color && *q != color {
            count += 1;
        }
    }
    count
}

fn headless_scene_app() -> App {
    let device = RenderDevice::shared_headless().expect("headless GPU (lavapipe)");
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, RenderPlugin { headless: true }))
        .insert_resource(device)
        .insert_resource(deterministic_settings())
        .insert_resource(Environment {
            ibl: false,
            ambient_lux: 18_000.0,
            double_sided: true,
        });
    let cam = Transform::from_translation(Vec3::new(0.0, 0.0, 3.0));
    app.world_mut().spawn((
        cam,
        GlobalTransform(cam.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
            ..Camera::default()
        },
    ));
    let sun = Transform::default();
    app.world_mut().spawn((
        sun,
        GlobalTransform(sun.compute_affine()),
        DirectionalLight {
            direction: [0.2, -1.0, -0.4],
            color: [1.0; 3],
            illuminance: 90_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
    ));
    app
}

fn sample_cache_key() -> regia_render::pipeline_cache::PipelineCacheKey {
    regia_render::pipeline_cache::PipelineCacheKey {
        backend: "Vulkan".into(),
        vendor: 0x10de,
        device: 0x2684,
        driver: "test-driver".into(),
        driver_info: "1.0.0".into(),
        wgpu_version: regia_render::pipeline_cache::WGPU_VERSION.into(),
        shader_hash: "0123456789abcdef".into(),
    }
}

fn authorized_permissions() -> AgentPermissions {
    let mut permissions: BTreeSet<String> = AgentConfig::default().permissions;
    permissions.insert("tools".into());
    AgentPermissions {
        config: AgentConfig {
            read_only: false,
            permissions,
            ..AgentConfig::default()
        },
        source: None,
    }
}

/// `AgentPlugin::finish` loads `.regia/agent.toml` and replaces any `AgentPermissions` inserted
/// before the plugin. Tests that need a profile write it here so the reload matches the insert.
fn write_agent_toml(project: &TempDir, body: &str) {
    let dir = regia_core::brand::project_state_dir(project.path());
    std::fs::create_dir_all(&dir).expect("state dir");
    write_atomic(&dir.join("agent.toml"), body.as_bytes()).expect("agent.toml");
}

const TOOLS_AGENT_TOML: &str =
    "read_only = false\npermissions = [\"read\", \"edit_scene\", \"assets\", \"play\", \"tools\"]\n";
const READ_ONLY_AGENT_TOML: &str = "read_only = true\npermissions = [\"read\"]\n";

fn authorized_reporter() -> CrashReporter {
    CrashReporter {
        endpoint: "https://reports.example.com/ingest".into(),
        consent: true,
        ..CrashReporter::default()
    }
}

fn error_code(err: &regia_agent::protocol::RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|d| d.get("code").or_else(|| d.get("reason")))
        .and_then(Value::as_str)
}

#[test]
fn ki_tl_027_overlay_depth() {
    let _gpu = GPU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = TempDir::new("ki-tl-027-depth");
    let mut app = headless_scene_app();

    // Opaque wall at z = 0 spanning the full view.
    let (wall_mesh, wall_mat) = quad(3.0, 3.0, [0.25, 0.35, 0.45, 1.0]);
    let wall_t = Transform::default();
    app.world_mut().spawn((
        wall_t,
        GlobalTransform(wall_t.compute_affine()),
        MeshRenderer::new(wall_mesh, wall_mat),
    ));

    // Collider in front of the wall on the left half (x = -0.6, z = +1.0): must be visible.
    let front_t = Transform::from_translation(Vec3::new(-0.6, 0.0, 1.0));
    app.world_mut().spawn((
        front_t,
        GlobalTransform(front_t.compute_affine()),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::splat(0.25),
            },
            ..Collider::default()
        },
    ));

    // Collider behind the opaque wall on the right half (x = +0.6, z = -1.0): must be occluded.
    let back_t = Transform::from_translation(Vec3::new(0.6, 0.0, -1.0));
    app.world_mut().spawn((
        back_t,
        GlobalTransform(back_t.compute_affine()),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::splat(0.25),
            },
            ..Collider::default()
        },
    ));

    let mut harness = AgentHarness::from_app(app, &project);
    let (w, h) = (160u32, 120u32);
    let plain = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
            }),
        ),
        w,
        h,
    );
    let depth_tested = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
                "overlays": ["colliders"],
            }),
        ),
        w,
        h,
    );
    let left_front = new_color_pixels_in_x(&depth_tested, &plain, w, 0..(w / 2), COLLIDER_COLOR);
    let right_occluded = new_color_pixels_in_x(&depth_tested, &plain, w, (w / 2)..w, COLLIDER_COLOR);
    assert!(
        left_front > 20,
        "unoccluded front collider must draw pixels on the left: {left_front}"
    );
    assert_eq!(
        right_occluded, 0,
        "collider behind opaque wall must be depth-occluded: got {right_occluded} pixels"
    );

    // Explicit x-ray opt-out (`overlay_depth_test: false`) draws the occluded collider.
    let xray = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
                "overlays": ["colliders"],
                "overlay_depth_test": false,
            }),
        ),
        w,
        h,
    );
    let right_xray = new_color_pixels_in_x(&xray, &plain, w, (w / 2)..w, COLLIDER_COLOR);
    assert!(
        right_xray > 15,
        "overlay_depth_test=false must draw the behind-wall collider: {right_xray}"
    );
}

#[test]
fn ki_tl_027_hull_label() {
    let _gpu = GPU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = TempDir::new("ki-tl-027-hull");
    let mut app = headless_scene_app();

    // A tetrahedron has 4 vertices and 6 hull edges; its AABB box has 12 edges and extra corners.
    let tetra = vec![
        Vec3::new(-0.6, -0.5, -0.4),
        Vec3::new(0.6, -0.5, -0.4),
        Vec3::new(0.0, -0.5, 0.6),
        Vec3::new(0.0, 0.6, 0.0),
    ];
    let hull_t = Transform::from_translation(Vec3::new(0.0, 0.0, 0.0));
    app.world_mut().spawn((
        Name::new("PrismHull"),
        hull_t,
        GlobalTransform(hull_t.compute_affine()),
        Collider {
            shape: ColliderShape::ConvexHull {
                points: tetra.clone(),
            },
            ..Collider::default()
        },
    ));
    // A background floor quad so the offscreen scene is renderable.
    let (bg_mesh, bg_mat) = quad(0.2, 0.2, [0.2, 0.2, 0.3, 1.0]);
    let bg_t = Transform::from_translation(Vec3::new(0.0, -1.5, -1.0));
    app.world_mut().spawn((
        bg_t,
        GlobalTransform(bg_t.compute_affine()),
        MeshRenderer::new(bg_mesh, bg_mat),
    ));

    // Geometry check: convex hull emits the 6 tetrahedron edges, not 12 AABB box edges.
    let segments = regia_agent::seeing_overlays::collider_segments(app.world());
    assert_eq!(
        segments.len(),
        6,
        "tetrahedron convex hull must emit 6 hull edges, not 12 AABB edges: got {}",
        segments.len()
    );
    for seg in &segments {
        for endpoint in [Vec3::from_array(seg.a), Vec3::from_array(seg.b)] {
            assert!(
                tetra.iter().any(|v| (*v - endpoint).length() < 1e-4),
                "segment endpoint {endpoint:?} is not a hull vertex (looks like an AABB corner)"
            );
        }
    }

    // Visual check: `overlays: ["colliders"]` draws the hull AND its label pixels.
    let mut harness = AgentHarness::from_app(app, &project);
    let (w, h) = (160u32, 120u32);
    let plain = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
            }),
        ),
        w,
        h,
    );
    let with_hull = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
                "overlays": ["colliders"],
            }),
        ),
        w,
        h,
    );
    let hull_pixels = new_color_pixels_in_x(&with_hull, &plain, w, 0..w, COLLIDER_COLOR);
    let label_text_pixels = new_color_pixels_in_x(&with_hull, &plain, w, 0..w, LABEL_COLOR);
    let label_box_pixels = new_color_pixels_in_x(&with_hull, &plain, w, 0..w, LABEL_BACKING);
    assert!(hull_pixels > 30, "hull edges must draw: {hull_pixels}");
    assert!(
        label_text_pixels > 10 && label_box_pixels > 20,
        "convex hull overlay must draw a label (text={label_text_pixels}, backing={label_box_pixels})"
    );
}

#[test]
fn ki_tl_027_ui_safe_area() {
    let _gpu = GPU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = TempDir::new("ki-tl-027-ui-safe");
    let device = RenderDevice::shared_headless().expect("headless GPU (lavapipe)");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        UiPlugin::code_only(),
    ))
    .insert_resource(device)
    .add_message::<regia_platform::WindowResized>()
    .add_message::<regia_platform::WindowScaleFactorChanged>()
    .add_message::<regia_platform::CursorMoved>()
    .add_message::<regia_platform::MouseButtonInput>()
    .add_message::<regia_platform::TouchInput>()
    .add_message::<regia_platform::MouseWheel>()
    .add_message::<regia_platform::KeyboardInput>()
    .add_message::<regia_platform::ImeEvent>();

    // Top-left anchored 20x20 white panel inside a SafeAreaPadding root.
    let root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            SafeAreaPadding,
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                justify_content: JustifyContent::Start,
                align_items: Align::Start,
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let panel = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(20.0), Dimension::Points(20.0)],
                ..Default::default()
            }),
            Background {
                kind: regia_ui::node::BackgroundKind::Color(UiColor::from_srgb8(255, 255, 255, 255)),
            },
        ))
        .id();
    app.world_mut().entity_mut(root).add_child(panel);

    let mut harness = AgentHarness::from_app(app, &project);
    let (w, h) = (200u32, 160u32);
    let reply = harness.call(
        "seeing.screenshot",
        json!({
            "target": "ui",
            "width": w,
            "height": h,
            "safe_area": [40, 30, 10, 10],
            "calibration": "neutral",
        }),
    );
    let rgba = decode_png(&reply, w, h);
    // Default 5% landscape safe area would place the 20x20 box at (10..30, 8..28).
    // With safe_area: [40, 30, 10, 10], (15, 12) must be transparent and (50, 40) must be white.
    assert_eq!(
        pixel(&rgba, w, 15, 12),
        [0, 0, 0, 0],
        "default safe-area spot must be empty when custom safe_area inset is passed"
    );
    assert_eq!(
        pixel(&rgba, w, 50, 40),
        [255, 255, 255, 255],
        "UI panel must shift to the custom safe_area [40, 30, 10, 10]"
    );

    // Invalid safe_area (insets collapse the viewport) must be refused.
    let err = harness.call_err(
        "seeing.screenshot",
        json!({
            "target": "ui",
            "width": w,
            "height": h,
            "safe_area": [120, 0, 100, 0],
        }),
    );
    assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);
}

#[test]
fn ki_tl_028_overlap_policy() {
    let overlapping = json!({
        "include_stitched": true,
        "bundles": [{
            "name": "parts",
            "files": {
                "manifest.txt": "session: s1\nseq: 1\nentry\tbytes\trange\napp.jsonl.from-0\t22\t0..10\napp.jsonl.from-5\t22\t5..15\n",
                "app.jsonl.from-0": "{\"t_ms\":1,\"msg\":\"a\"}\n",
                "app.jsonl.from-5": "{\"t_ms\":2,\"msg\":\"b\"}\n"
            }
        }]
    });

    // Default policy ("reject") refuses overlapping ranges with logs_triage_overlap.
    let default_err = regia_agent::log_triage::triage(&overlapping).expect_err("default rejects overlap");
    assert_eq!(error_code(&default_err), Some("logs_triage_overlap"));

    // Explicit "split" policy preserves both pieces without guessing a byte trim and records overlap metadata.
    let mut split_req = overlapping.clone();
    split_req["settings"] = json!({ "overlap_policy": "split" });
    let split_out = regia_agent::log_triage::triage(&split_req).expect("split policy succeeds");
    assert_eq!(split_out["sessions"][0]["records"], 2);
    assert_eq!(split_out["sessions"][0]["source_overlaps"], 1);
    let overlaps = split_out["files"][0]["overlaps"]
        .as_array()
        .expect("overlaps array");
    assert_eq!(overlaps.len(), 1);
    assert_eq!(overlaps[0]["start"], 5);
    assert_eq!(overlaps[0]["prev_end"], 10);
    assert_eq!(overlaps[0]["policy"], "split");

    // Invalid policy name returns logs_triage_settings.
    let mut bad_req = overlapping;
    bad_req["settings"] = json!({ "overlap_policy": "merge" });
    let bad_err = regia_agent::log_triage::triage(&bad_req).expect_err("invalid policy rejected");
    assert_eq!(error_code(&bad_err), Some("logs_triage_settings"));
}

#[test]
fn ki_tl_028_percentile_labels() {
    // 1) Periodic frame summaries only: must be labeled as summary_percentiles, not per-frame.
    let summary_lines = concat!(
        "{\"t_ms\":1000,\"target\":\"regia::frame_summary\",\"data\":{\"p50_ms\":10.0,\"p99_ms\":25.0}}\n",
        "{\"t_ms\":2000,\"target\":\"regia::frame_summary\",\"data\":{\"p50_ms\":20.0,\"p99_ms\":40.0}}\n",
        "{\"t_ms\":3000,\"target\":\"regia::frame_summary\",\"data\":{\"p50_ms\":30.0,\"p99_ms\":35.0}}\n",
    );
    let summary_out = regia_agent::log_triage::triage(&json!({
        "bundles": [{"name": "sum", "files": {"s.jsonl": summary_lines}}]
    }))
    .expect("summary triage");
    let fp = &summary_out["sessions"][0]["frame_percentiles"];
    assert_eq!(fp["basis"], "summary_percentiles");
    assert_eq!(fp["sample_count"], 3);
    assert_eq!(fp["summary_p50_median_ms"], 20.0);
    assert_eq!(fp["summary_p99_max_ms"], 40.0);
    assert!(
        fp["p50_ms"].is_null(),
        "summary-only input must not claim per-frame p50_ms: {fp}"
    );

    // 2) Raw individual frame samples: must be labeled as frames and match the percentile math.
    let frame_lines = "{\"t_ms\":1000,\"target\":\"regia::summary\",\"data\":{\"frames\":[{\"frame_ms\":10.0},{\"frame_ms\":20.0},{\"frame_ms\":30.0},{\"frame_ms\":40.0}]}}\n";
    let frame_out = regia_agent::log_triage::triage(&json!({
        "bundles": [{"name": "frm", "files": {"f.jsonl": frame_lines}}]
    }))
    .expect("frame triage");
    let fp2 = &frame_out["sessions"][0]["frame_percentiles"];
    assert_eq!(fp2["basis"], "frames");
    assert_eq!(fp2["sample_count"], 4);
    assert_eq!(fp2["p50_ms"], 20.0);
    assert_eq!(fp2["p99_ms"], 40.0);
}

#[test]
fn ki_tl_029_rejects_bad_payload() {
    let _lock = CACHE_DIR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = TempDir::new("ki-tl-029-bad-payload");
    let cache_dir = TempDir::new("ki-tl-029-bad-cache");
    let _guard = CacheDirGuard::set(cache_dir.path().to_path_buf());

    let key = sample_cache_key();
    let mut corrupt = regia_render::pipeline_cache::encode(&key, b"valid-pipeline-bytes");
    // Flip the last payload byte so header/key parse cleanly but blake3 checksum fails.
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    write_atomic(&cache_dir.join("pipelines-corrupt.fpc"), &corrupt).expect("write corrupt");
    write_agent_toml(&project, TOOLS_AGENT_TOML);

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(authorized_permissions())
        .insert_resource(authorized_reporter());
    let mut harness = AgentHarness::from_app(app, &project);

    // Explicit acceptance/upload authorization request must reject with documented code.
    let err = harness.call_err(
        "diagnostics.report_sources",
        json!({
            "authorize_upload": true,
            "cache_name": "pipelines-corrupt.fpc",
        }),
    );
    assert_eq!(
        error_code(&err),
        Some("report_sources_invalid_payload"),
        "corrupt payload must fail with report_sources_invalid_payload: {err:?}"
    );

    // Default listing must not accept the corrupt cache's key either.
    let list = harness.call("diagnostics.report_sources", json!({}));
    let cache = list["artifacts"]
        .as_array()
        .expect("artifacts")
        .iter()
        .find(|a| a["kind"] == "pipeline_cache")
        .expect("pipeline_cache artifact");
    assert!(
        cache["pipeline_key"].is_null(),
        "corrupt payload must not expose an accepted pipeline_key: {cache}"
    );
    assert_eq!(cache["payload_valid"], false);
    assert_eq!(cache["upload_authorized"], false);
    assert!(
        list["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .any(|i| i["code"] == "report_sources_invalid_payload"),
        "issues must record report_sources_invalid_payload: {list}"
    );
}

#[test]
fn ki_tl_029_rejects_unauthorized() {
    let _lock = CACHE_DIR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = TempDir::new("ki-tl-029-unauth");
    let cache_dir = TempDir::new("ki-tl-029-unauth-cache");
    let _guard = CacheDirGuard::set(cache_dir.path().to_path_buf());

    let key = sample_cache_key();
    let valid = regia_render::pipeline_cache::encode(&key, b"valid-pipeline-bytes");
    write_atomic(&cache_dir.join("pipelines-valid.fpc"), &valid).expect("write valid");
    write_agent_toml(&project, READ_ONLY_AGENT_TOML);

    // Case A: read-only / fail-closed profile (even with CrashReporter consent).
    let mut app_ro = App::new();
    app_ro
        .add_plugins(MinimalPlugins)
        .insert_resource(AgentPermissions {
            config: AgentConfig::fail_closed(),
            source: None,
        })
        .insert_resource(authorized_reporter());
    let mut harness_ro = AgentHarness::from_app(app_ro, &project);
    let err_ro = harness_ro.call_err(
        "diagnostics.report_sources",
        json!({
            "authorize_upload": true,
            "cache_name": "pipelines-valid.fpc",
        }),
    );
    assert_eq!(
        error_code(&err_ro),
        Some("report_sources_unauthorized"),
        "read-only caller must be rejected with report_sources_unauthorized: {err_ro:?}"
    );

    // Case B: tools permission granted, but CrashReporter consent is false.
    let project_b = TempDir::new("ki-tl-029-noconsent");
    write_agent_toml(&project_b, TOOLS_AGENT_TOML);
    let mut app_nc = App::new();
    app_nc
        .add_plugins(MinimalPlugins)
        .insert_resource(authorized_permissions())
        .insert_resource(CrashReporter {
            endpoint: "https://reports.example.com/ingest".into(),
            consent: false,
            ..CrashReporter::default()
        });
    let mut harness_nc = AgentHarness::from_app(app_nc, &project_b);
    let err_nc = harness_nc.call_err(
        "diagnostics.report_sources",
        json!({
            "authorize_upload": true,
            "cache_name": "pipelines-valid.fpc",
        }),
    );
    assert_eq!(
        error_code(&err_nc),
        Some("report_sources_unauthorized"),
        "missing consent must be rejected with report_sources_unauthorized: {err_nc:?}"
    );

    // Default listing without authorization must also mark upload_authorized=false and not accept key.
    let list_nc = harness_nc.call("diagnostics.report_sources", json!({}));
    let cache = list_nc["artifacts"]
        .as_array()
        .expect("artifacts")
        .iter()
        .find(|a| a["kind"] == "pipeline_cache")
        .expect("cache artifact");
    assert!(
        cache["pipeline_key"].is_null(),
        "unauthorized caller must not accept key: {cache}"
    );
    assert_eq!(cache["upload_authorized"], false);

    // Positive control: valid payload + authorized caller succeeds (and uploads nothing over network).
    let project_ok = TempDir::new("ki-tl-029-ok");
    write_agent_toml(&project_ok, TOOLS_AGENT_TOML);
    let mut app_ok = App::new();
    app_ok
        .add_plugins(MinimalPlugins)
        .insert_resource(authorized_permissions())
        .insert_resource(authorized_reporter());
    let mut harness_ok = AgentHarness::from_app(app_ok, &project_ok);
    let ok = harness_ok.call(
        "diagnostics.report_sources",
        json!({
            "authorize_upload": true,
            "cache_name": "pipelines-valid.fpc",
        }),
    );
    assert_eq!(ok["upload_authorized"], true);
    let accepted = ok["accepted_cache_keys"].as_array().expect("accepted_cache_keys");
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["pipeline_key"]["shader_hash"], key.shader_hash);
}

#[test]
fn ki_tl_030_trace_budget_from_toml() {
    // Custom trace budget that is NOT the old hardcoded high/1080 constant (5.7 / 7.5).
    let custom_toml = r#"
[trace_budgets.high."1080"]
avg_ms_max = 10.0
p99_ms_max = 12.0
"#;
    let csv_of = |vals: &[f64]| {
        let mut s = String::from("frame,ms,game,render,gpu\n");
        for (i, v) in vals.iter().enumerate() {
            s.push_str(&format!("{i},{v:.2},0,0,0\n"));
        }
        s
    };

    // Trace 1: 8.5 ms average and 9.0 ms p99 — exceeds old constant (5.7 / 7.5), passes custom (10.0 / 12.0).
    let passing = csv_of(&[8.5; 20]);
    let pass_out = regia_agent::perf_gate::perf_gate(&json!({
        "run": { "frames-high-1920x1080.csv": passing },
        "thresholds": custom_toml,
    }))
    .expect("trace perf_gate pass");
    assert_eq!(
        pass_out["overall"], "PASS",
        "trace under custom budget (10.0/12.0) must PASS even though it exceeds old 5.7/7.5: {pass_out}"
    );

    // Trace 2: 11.0 ms average and 13.0 ms p99 — exceeds custom budget (10.0 / 12.0), must FAIL.
    let failing = csv_of(&[11.0, 11.0, 11.0, 11.0, 11.0, 11.0, 11.0, 11.0, 11.0, 13.0]);
    let fail_out = regia_agent::perf_gate::perf_gate(&json!({
        "run": { "frames-high-1920x1080.csv": failing },
        "thresholds": custom_toml,
    }))
    .expect("trace perf_gate fail");
    assert_eq!(
        fail_out["overall"], "FAIL",
        "trace exceeding custom budget (10.0/12.0) must FAIL: {fail_out}"
    );
    let checks = fail_out["rows"][0]["checks"].as_array().expect("checks");
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "budget.avg" && c["status"] == "FAIL")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "budget.p99" && c["status"] == "FAIL")
    );

    // The shipped perf-gate.toml holds trace_budgets data and documents the percentile definition.
    let shipped_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../regia_cli/perf-gate.toml");
    let shipped = std::fs::read_to_string(&shipped_path).expect("read perf-gate.toml");
    let doc: toml::Value = toml::from_str(&shipped).expect("parse perf-gate.toml");
    assert!(
        doc.get("trace_budgets").and_then(toml::Value::as_table).is_some(),
        "shipped perf-gate.toml must define [trace_budgets]"
    );
    assert!(
        shipped.to_ascii_lowercase().contains("nearest-rank"),
        "perf-gate.toml must document the shared percentile definition"
    );
}

#[test]
fn ki_tl_030_shared_percentile_definition() {
    // Non-uniform 10-sample series where linear interpolation (p50=14.5, p99=46.8) and
    // nearest-rank (p50=14.0, p99=50.0) disagree.
    let samples = [10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0, 50.0];
    let frames_json: Vec<Value> = samples.iter().map(|ms| json!({"frame_ms": ms})).collect();
    let log = json!({
        "target": "regia::summary",
        "phase": "play",
        "map": "map_a",
        "res_class": "1080p",
        "tier": "HIGH",
        "frames": frames_json,
    })
    .to_string();
    let thresholds = "[classes.\"1080p\".HIGH.default]\nframe_ms_p99_max = 100.0\n";
    let summary = regia_agent::perf_gate::perf_gate(&json!({
        "logs": [log],
        "thresholds": thresholds,
    }))
    .expect("summary perf_gate");
    let mut csv = String::from("frame,ms,game,render,gpu\n");
    for (i, ms) in samples.iter().enumerate() {
        csv.push_str(&format!("{i},{ms:.2},0,0,0\n"));
    }
    let trace = regia_agent::perf_gate::perf_gate(&json!({
        "run": { "frames-high-1920x1080.csv": csv },
    }))
    .expect("trace perf_gate");

    let s_p50 = summary["stats"]["map_a"]["frame_ms"]["p50"]
        .as_f64()
        .expect("summary p50");
    let s_p99 = summary["stats"]["map_a"]["frame_ms"]["p99"]
        .as_f64()
        .expect("summary p99");
    let t_p50 = trace["rows"][0]["p50_ms"].as_f64().expect("trace p50");
    let t_p99 = trace["rows"][0]["p99_ms"].as_f64().expect("trace p99");
    assert!(
        (s_p50 - t_p50).abs() < 1e-9,
        "summary p50 ({s_p50}) and trace p50 ({t_p50}) must share one percentile definition"
    );
    assert!(
        (s_p99 - t_p99).abs() < 1e-9,
        "summary p99 ({s_p99}) and trace p99 ({t_p99}) must share one percentile definition"
    );
}

#[test]
fn ki_tl_030_classes_only_thresholds_uses_default_trace_budgets() {
    // Summary-only thresholds from `book/agents/perf-gate.md` with `[classes]` and no
    // `[trace_budgets]` table must fall back to the shipped default trace budgets instead of
    // silently disarming trace-mode budgets.
    let classes_only = "[classes.\"1080p\".HIGH.default]\nfps_min = 60.0\nframe_ms_p99_max = 33.0\n";
    let mut slow_csv = String::from("frame,ms,game,render,gpu\n");
    for i in 0..20 {
        slow_csv.push_str(&format!("{i},30.00,0,0,0\n"));
    }

    let agent_out = regia_agent::perf_gate::perf_gate(&json!({
        "run": { "frames-high-1920x1080.csv": slow_csv },
        "thresholds": classes_only,
    }))
    .expect("trace perf_gate with classes-only thresholds");
    assert_eq!(
        agent_out["overall"], "FAIL",
        "classes-only thresholds must still fail a 30 ms high/1080 trace against default budgets: {agent_out}"
    );
    assert_eq!(agent_out["failed"], true);
    let checks = agent_out["rows"][0]["checks"].as_array().expect("checks");
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "budget.avg" && c["status"] == "FAIL"),
        "expected budget.avg FAIL in {checks:?}"
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "budget.p99" && c["status"] == "FAIL"),
        "expected budget.p99 FAIL in {checks:?}"
    );

    // Same contract through the CLI entry point (`regia logs perf-gate --run --thresholds FILE`).
    let dir = TempDir::new("ki-tl-030-classes-only");
    let run_dir = dir.join("run");
    std::fs::create_dir_all(&run_dir).expect("create run dir");
    write_atomic(&run_dir.join("frames-high-1920x1080.csv"), slow_csv.as_bytes()).expect("write csv");
    let cli_out = regia_agent::perf_gate::trace_main_with_thresholds(
        &regia_agent::perf_gate::TraceRequest {
            run_dir: run_dir.clone(),
            baseline_path: dir.join("baseline.json"),
            update_baseline: false,
            regression_pct: 10.0,
            hitch_ms: 25.0,
            json: true,
        },
        Some(classes_only),
    );
    assert_eq!(
        cli_out.code, 1,
        "CLI trace gate must exit 1 on 30 ms high/1080 with classes-only thresholds: stdout={} stderr={}",
        cli_out.stdout, cli_out.stderr
    );

    // An explicit empty `[trace_budgets]` table is the opt-out that disables trace budgets.
    let explicit_empty = "[trace_budgets]\n";
    let disabled_out = regia_agent::perf_gate::perf_gate(&json!({
        "run": { "frames-high-1920x1080.csv": slow_csv },
        "thresholds": explicit_empty,
    }))
    .expect("trace perf_gate with explicit empty trace_budgets");
    assert_eq!(disabled_out["overall"], "PASS", "{disabled_out}");
    let disabled_checks = disabled_out["rows"][0]["checks"].as_array().expect("checks");
    assert!(
        disabled_checks
            .iter()
            .any(|c| c["name"] == "budget" && c["status"] == "NO DATA"),
        "explicit empty [trace_budgets] should report NO DATA: {disabled_checks:?}"
    );

    // Non-table `trace_budgets` is rejected as invalid thresholds.
    let bad_err = regia_agent::perf_gate::perf_gate(&json!({
        "run": { "frames-high-1920x1080.csv": slow_csv },
        "thresholds": "trace_budgets = 42\n",
    }))
    .expect_err("non-table trace_budgets must fail");
    assert_eq!(error_code(&bad_err), Some("logs_perf_gate_thresholds"));
}

#[test]
fn ki_tl_027_overlay_depth_scaled_1080p() {
    let _gpu = GPU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let project = TempDir::new("ki-tl-027-depth-scaled");
    let mut app = headless_scene_app();

    // Documented 0.67 render scale budget at 1920x1080: FrameQuality::scaled_extent rounds half up
    // to 1286x724 (whereas truncating integer division produces 1286x723 and misses the depth target).
    let mut settings = deterministic_settings();
    settings.profile.render_scale = 0.67;
    settings.profile.anti_aliasing = AntiAliasing::Taa;
    settings.profile.ssao = SsaoMode::Off;
    settings.profile.physical_atmosphere = false;
    settings.profile.volumetric_fog = false;
    settings.profile.volumetric_clouds = false;
    settings.profile.screen_space_gi = false;
    settings.profile.ssr = false;
    let quality = FrameQuality::from_profile(&settings.profile);
    assert_eq!(quality.render_scale_permille, 670);
    assert!(quality.taau);
    assert_eq!(quality.scaled_extent(1920, 1080), (1286, 724));
    app.insert_resource(settings);

    // Opaque wall at z = 0 spanning the full view.
    let (wall_mesh, wall_mat) = quad(3.0, 3.0, [0.25, 0.35, 0.45, 1.0]);
    let wall_t = Transform::default();
    app.world_mut().spawn((
        wall_t,
        GlobalTransform(wall_t.compute_affine()),
        MeshRenderer::new(wall_mesh, wall_mat),
    ));

    // Collider in front of the wall on the left half (x = -0.6, z = +1.0): must be visible.
    let front_t = Transform::from_translation(Vec3::new(-0.6, 0.0, 1.0));
    app.world_mut().spawn((
        front_t,
        GlobalTransform(front_t.compute_affine()),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::splat(0.25),
            },
            ..Collider::default()
        },
    ));

    // Collider behind the opaque wall on the right half (x = +0.6, z = -1.0): must be occluded.
    let back_t = Transform::from_translation(Vec3::new(0.6, 0.0, -1.0));
    app.world_mut().spawn((
        back_t,
        GlobalTransform(back_t.compute_affine()),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::splat(0.25),
            },
            ..Collider::default()
        },
    ));

    let mut harness = AgentHarness::from_app(app, &project);
    let (w, h) = (1920u32, 1080u32);
    let plain = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
            }),
        ),
        w,
        h,
    );
    let depth_tested = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
                "overlays": ["colliders"],
            }),
        ),
        w,
        h,
    );
    let last_extent = harness
        .app
        .world()
        .resource::<regia_render::runtime::RuntimeRenderer>()
        .0
        .last_extent()
        .expect("last_extent recorded");
    assert_eq!(last_extent.output, (w, h));
    assert_eq!(last_extent.internal, (1286, 724));

    let left_front = new_color_pixels_in_x(&depth_tested, &plain, w, 0..(w / 2), COLLIDER_COLOR);
    let right_occluded = new_color_pixels_in_x(&depth_tested, &plain, w, (w / 2)..w, COLLIDER_COLOR);
    assert!(
        left_front > 20,
        "unoccluded front collider must draw pixels at 670-permille 1080p: {left_front}"
    );
    assert_eq!(
        right_occluded, 0,
        "collider behind opaque wall must be depth-occluded at 670-permille 1080p: got {right_occluded} pixels"
    );

    let xray = decode_png(
        &harness.call(
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": w,
                "height": h,
                "hud": false,
                "calibration": "neutral",
                "overlays": ["colliders"],
                "overlay_depth_test": false,
            }),
        ),
        w,
        h,
    );
    let right_xray = new_color_pixels_in_x(&xray, &plain, w, (w / 2)..w, COLLIDER_COLOR);
    assert!(
        right_xray > 15,
        "overlay_depth_test=false must draw the behind-wall collider at 670-permille 1080p: {right_xray}"
    );
}

#[test]
fn ki_tl_028_summary_percentile_definition_label() {
    let summary_lines = concat!(
        "{\"t_ms\":1000,\"target\":\"regia::frame_summary\",\"data\":{\"p50_ms\":10.0,\"p99_ms\":25.0}}\n",
        "{\"t_ms\":2000,\"target\":\"regia::frame_summary\",\"data\":{\"p50_ms\":20.0,\"p99_ms\":40.0}}\n",
        "{\"t_ms\":3000,\"target\":\"regia::frame_summary\",\"data\":{\"p50_ms\":30.0,\"p99_ms\":35.0}}\n",
    );
    let summary_out = regia_agent::log_triage::triage(&json!({
        "bundles": [{"name": "sum", "files": {"s.jsonl": summary_lines}}]
    }))
    .expect("summary triage");
    let fp = &summary_out["sessions"][0]["frame_percentiles"];
    assert_eq!(fp["basis"], "summary_percentiles");
    assert_eq!(
        fp["definition"], "summary_record_linear",
        "summary_percentiles basis must label the summary-record aggregate instead of linear_interpolation: {fp}"
    );
    assert!(fp["p50_ms"].is_null());
    assert!(fp["p95_ms"].is_null());
    assert!(fp["p99_ms"].is_null());

    let frame_lines = "{\"t_ms\":1000,\"target\":\"regia::summary\",\"data\":{\"frames\":[{\"frame_ms\":10.0},{\"frame_ms\":20.0},{\"frame_ms\":30.0},{\"frame_ms\":40.0}]}}\n";
    let frame_out = regia_agent::log_triage::triage(&json!({
        "bundles": [{"name": "frm", "files": {"f.jsonl": frame_lines}}]
    }))
    .expect("frame triage");
    let fp2 = &frame_out["sessions"][0]["frame_percentiles"];
    assert_eq!(fp2["basis"], "frames");
    assert_eq!(fp2["definition"], "nearest_rank");
}
