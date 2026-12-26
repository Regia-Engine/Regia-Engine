// SPDX-License-Identifier: MPL-2.0
//! Real dispatcher, viewport and read-only capture: graph order, images and freeze/resume.
use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::render::{PaneRequest, render_pane, render_pane_gpu};
use regia_editor::viewport::EditorCamera;
use regia_editor::views::ViewKind;
use regia_render::{DebugViewMode, FrameRenderer, RuntimeRenderer};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

/// One GPU test of this binary at a time: each test opens its own headless device, and concurrent
/// device create-and-drop in one process live-locks the NVIDIA driver (ADR-1438, ADR-1439). Held for
/// the whole test body, declared before the device so the device drops first (ADR-11276).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next: u64,
}
impl Agent {
    fn new(root: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 100_000;
        permissions.config.heavy_rate_limit_per_second = 100_000;
        app.insert_resource(permissions);
        app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        Self { app, inbox, next: 0 }
    }
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        let answer = answer.try_recv().expect("one deterministic dispatch frame");
        match (answer.result, answer.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            _ => panic!("empty reply"),
        }
    }
}

#[test]
fn frame_debugger_dispatcher_captures_graph_images_and_freezes_until_resume() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = regia_test_utils::unique_temp_dir("frame-debugger-agent");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    let entity = agent.app.world_mut().spawn(Transform::default()).id();
    let request = PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: EditorCamera::default(),
        width: 96,
        height: 64,
        ids: true,
        warm_frames: 0,
        debug_view: DebugViewMode::BaseColor,
        reference: None,
    };
    let control = render_pane(&device, agent.app.world_mut(), &request).expect("control frame");
    agent
        .call("editor.command", json!({"run":"view.toggle_frame_debugger"}))
        .expect("show panel command");
    assert_eq!(
        agent
            .call("editor.frame_capture", json!({"action":"state"}))
            .expect("open state")["open"],
        true
    );
    let schema = agent
        .call("agent.schema", json!({"method":"editor.frame_capture"}))
        .expect("schema");
    assert!(schema.to_string().contains("frame_capture_action"), "{schema}");
    assert_eq!(
        agent
            .call("editor.frame_capture", json!({"action":"start"}))
            .expect("start")["state"],
        "pending"
    );
    let captured = render_pane(&device, agent.app.world_mut(), &request).expect("next frame");
    assert_eq!(
        captured.image.pixels, control.image.pixels,
        "capture observers changed the image"
    );
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen");
    let graph = agent.call("render.graph", json!({})).expect("render.graph");
    let names: Vec<_> = state["passes"]
        .as_array()
        .expect("passes")
        .iter()
        .map(|row| row["name"].clone())
        .collect();
    assert_eq!(json!(names), graph["graph"]["order"]);
    assert_eq!(state["recorded"], graph["dispatch"]["recorded"]);
    let expected_png = regia_editor::render::viewport_png_base64(&captured.image).expect("PNG");
    let mut saw_final = false;
    let mut saw_depth = false;
    // Pass-boundary copies (ADR-7860): a plain start copies after every built-in pass.
    assert_eq!(state["pass_copies"], true);
    let mut pass_copies = 0;
    for index in 0..names.len() {
        let pass = agent
            .call("editor.frame_pass", json!({"index":index}))
            .expect("pass");
        for target in pass["targets"].as_array().expect("targets") {
            if target["checkpoint"] == "frame_capture_overlay" && target["resource"] == "output" {
                assert_eq!(target["png_base64"], expected_png);
                saw_final = true;
            }
            if target["resource"] == "depth" && target["png_base64"].is_string() {
                saw_depth = true;
            }
            let checkpoint = target["checkpoint"].as_str().expect("checkpoint");
            if !checkpoint.starts_with("frame_capture_") && target["png_base64"].is_string() {
                assert_eq!(
                    target["after_pass"], pass["name"],
                    "a pass copy sits on its own row"
                );
                assert!(
                    graph["dispatch"]["recorded"]
                        .as_array()
                        .is_some_and(|recorded| recorded.contains(&pass["name"])),
                    "{target}"
                );
                pass_copies += 1;
            }
        }
    }
    assert!(saw_final && saw_depth, "missing color or depth checkpoint");
    assert!(pass_copies > 0, "no pass-boundary copy reached editor.frame_pass");
    let resized_request = PaneRequest {
        width: 128,
        height: 96,
        ..request.clone()
    };
    let resized = render_pane(&device, agent.app.world_mut(), &resized_request).expect("resize frozen");
    assert_eq!(resized.image.size, [128, 96]);
    let ids = resized.ids.expect("scaled picking buffer");
    assert_eq!((ids.width, ids.height), (128, 96));
    assert_eq!(ids.ids.len(), 128 * 96);
    assert_eq!(ids.distance.len(), 128 * 96);
    let before = agent.app.world().resource::<RuntimeRenderer>().0.frame_index();
    agent
        .app
        .world_mut()
        .get_mut::<Transform>(entity)
        .expect("entity")
        .translation
        .x = 20.0;
    agent.app.update();
    let frozen = render_pane(&device, agent.app.world_mut(), &request).expect("frozen frame");
    assert_eq!(frozen.image.pixels, captured.image.pixels);
    assert_eq!(
        agent.app.world().resource::<RuntimeRenderer>().0.frame_index(),
        before,
        "frozen view rendered again"
    );
    let gpu = render_pane_gpu(&device, agent.app.world_mut(), &request).expect("immutable GPU picture");
    let other = PaneRequest {
        pane: 1,
        ..request.clone()
    };
    let changed =
        render_pane(&device, agent.app.world_mut(), &other).expect("another pane reuses renderer targets");
    assert_ne!(
        changed.image.pixels, captured.image.pixels,
        "the other pane must overwrite its target with a different picture"
    );
    let kept = regia_render::read_rgba8(
        &device.device,
        &device.queue,
        &gpu.target.texture,
        gpu.target.width,
        gpu.target.height,
    )
    .expect("frozen target");
    let kept = egui::ColorImage::from_rgba_unmultiplied([96, 64], &kept);
    assert_eq!(
        kept.pixels, captured.image.pixels,
        "another pane overwrote the frozen GPU texture"
    );
    assert_eq!(
        agent
            .call("editor.frame_capture", json!({"action":"resume"}))
            .expect("resume")["state"],
        "idle"
    );
    let live = render_pane(&device, agent.app.world_mut(), &request).expect("live again");
    assert_ne!(live.image.pixels, captured.image.pixels);
    // The actual agent capture route also services a pending frame without a GUI host, here
    // with a pass list and a budget.
    let second = agent
        .call(
            "editor.frame_capture",
            json!({"action":"start", "passes":["post_stack"], "budget_bytes":1_048_576}),
        )
        .expect("second capture");
    assert_eq!(second["request"]["passes"], json!(["post_stack"]));
    agent
        .call(
            "editor.capture_viewport",
            json!({"width":96, "height":64, "debug_view":"base_color"}),
        )
        .expect("agent viewport screenshot");
    assert_eq!(
        agent
            .call("editor.frame_capture", json!({"action":"state"}))
            .expect("second state")["completed"],
        2
    );
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("final resume");
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A flat quad of `half` metres on the ground plane, centred at the origin.
fn quad(half: f32) -> regia_render::CpuMesh {
    let v = |x: f32, z: f32| {
        regia_render::LabVertex::from_pos_normal_uv([x, 0.0, z], [0.0, 1.0, 0.0], [0.0, 0.0])
    };
    regia_render::CpuMesh {
        vertices: vec![v(-half, -half), v(half, -half), v(half, half), v(-half, half)],
        indices: vec![0, 2, 1, 0, 3, 2],
    }
}

/// P-310 acceptance (ADR-8224), lavapipe: a scene of three mesh entities captured through the
/// dispatcher lists three opaque draws in the forward pass naming exactly those three entities
/// (other opaque records, such as the editor's backdrop, name none of them), with their index
/// counts; `editor.frame_draw` selects a draw and its entity becomes the editor selection. Frames
/// without a capture, before and after a start that was resumed before any frame, push no draw
/// record and make the same counted device calls and allocations as each other.
#[test]
fn frame_debugger_three_meshes_list_three_opaque_draws_and_select_their_entities() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    use std::sync::Arc;
    let root = regia_test_utils::unique_temp_dir("frame-debugger-draws");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    let material = Arc::new(regia_render::LabMaterial {
        base_color: [0.6, 0.6, 0.6, 1.0],
        double_sided: true,
        ..regia_render::LabMaterial::default()
    });
    let entities: Vec<_> = [-1.7_f32, 0.0, 1.7]
        .into_iter()
        .enumerate()
        .map(|(i, x)| {
            agent
                .app
                .world_mut()
                .spawn((
                    Transform::from_translation(regia_core::math::Vec3::new(x, 0.0, 0.0)),
                    regia_render::MeshRenderer::new(
                        Arc::new(quad(0.5 + 0.1 * i as f32)),
                        Arc::clone(&material),
                    ),
                ))
                .id()
        })
        .collect();
    agent.app.update();
    let request = PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: EditorCamera {
            target: regia_core::math::Vec3::ZERO,
            distance: 6.0,
            yaw: 0.0,
            pitch: 1.2,
            ..EditorCamera::default()
        },
        width: 96,
        height: 64,
        ids: false,
        warm_frames: 0,
        debug_view: DebugViewMode::Lit,
        reference: None,
    };
    for _ in 0..3 {
        render_pane(&device, agent.app.world_mut(), &request).expect("warm frame");
    }
    // The off path: an unarmed frame, a start resumed before any frame, another unarmed frame.
    let log_before = regia_render::draw_log_counters();
    let before = regia_render::frame_path_counters();
    render_pane(&device, agent.app.world_mut(), &request).expect("unarmed frame");
    let unarmed = regia_render::frame_path_counters().since(before);
    agent
        .call("editor.frame_capture", json!({"action":"start"}))
        .expect("arm");
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("disarm");
    let before = regia_render::frame_path_counters();
    render_pane(&device, agent.app.world_mut(), &request).expect("disarmed frame");
    let disarmed = regia_render::frame_path_counters().since(before);
    assert_eq!(
        (
            disarmed.buffers,
            disarmed.textures,
            disarmed.bind_groups,
            disarmed.pipelines,
            disarmed.map_asyncs
        ),
        (
            unarmed.buffers,
            unarmed.textures,
            unarmed.bind_groups,
            unarmed.pipelines,
            unarmed.map_asyncs
        ),
        "arming and disarming changed an unarmed frame's allocations"
    );
    assert_eq!(
        regia_render::draw_log_counters().since(log_before),
        regia_render::DrawLogCounters::default(),
        "an unarmed frame recorded draws"
    );
    // The capture.
    agent
        .call("editor.frame_capture", json!({"action":"start"}))
        .expect("start");
    render_pane(&device, agent.app.world_mut(), &request).expect("captured frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen", "{}", state["error"]);
    let draws = state["draws"].as_array().expect("draws");
    let ours: Vec<&Value> = draws
        .iter()
        .filter(|d| d["counted"] == "opaque")
        .filter(|d| {
            d["entities"]
                .as_array()
                .is_some_and(|e| e.iter().any(|bits| entities.iter().any(|x| *bits == x.to_bits())))
        })
        .collect();
    assert_eq!(ours.len(), 3, "{draws:#?}");
    let mut named: Vec<u64> = ours
        .iter()
        .map(|d| {
            assert_eq!(d["pass"], "forward");
            assert_eq!(d["entities"].as_array().map(Vec::len), Some(1), "{d}");
            if d["indirect"] == false {
                assert_eq!(d["index_count"], 6, "{d}");
            }
            d["entity"].as_u64().expect("entity")
        })
        .collect();
    named.sort_unstable();
    let mut expected: Vec<u64> = entities.iter().map(|e| e.to_bits()).collect();
    expected.sort_unstable();
    assert_eq!(named, expected, "each entity's draw is listed once");
    let forward = state["passes"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == "forward"))
        .expect("forward row");
    assert_eq!(forward["draw_details"], "recorded");
    let opaque_count = draws.iter().filter(|d| d["counted"] == "opaque").count();
    assert_eq!(
        forward["draw_count"].as_u64(),
        Some((opaque_count + draws.iter().filter(|d| d["counted"] == "translucent").count()) as u64),
        "one record per counted forward draw"
    );
    // Selecting the middle entity's draw selects that entity.
    let middle = ours
        .iter()
        .find(|d| d["entity"] == entities[1].to_bits())
        .expect("middle draw");
    let picked = agent
        .call("editor.frame_draw", json!({"index": middle["index"]}))
        .expect("frame_draw");
    assert_eq!(picked["selected_entity"], entities[1].to_bits());
    let selection = agent.call("editor.get_selection", json!({})).expect("selection");
    assert!(
        selection.to_string().contains(&entities[1].to_bits().to_string()),
        "{selection}"
    );
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// P-310 item 3 (ADR-8224), lavapipe: with an in-process play window open, `editor.frame_capture
/// { action: "start", source: "play_window" }` captures the play window's next render of the
/// play world (through the same `render_play_window_gpu` the windowed editor calls), and the
/// capture lists the play world's three mesh draws; Resume releases the play window.
#[test]
fn frame_debugger_captures_the_in_process_play_window() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    use std::sync::Arc;
    let root = regia_test_utils::unique_temp_dir("frame-debugger-play-window");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::headless().expect("lavapipe");
    let mut play = App::new();
    play.add_plugins(MinimalPlugins);
    play.add_plugins(regia_scene::ScenePlugin);
    let material = Arc::new(regia_render::LabMaterial::default());
    for x in [-1.7_f32, 0.0, 1.7] {
        play.world_mut().spawn((
            Transform::from_translation(regia_core::math::Vec3::new(x, 0.0, 0.0)),
            regia_render::MeshRenderer::new(Arc::new(quad(0.5)), Arc::clone(&material)),
        ));
    }
    play.world_mut().insert_resource(EditorCamera {
        target: regia_core::math::Vec3::ZERO,
        distance: 6.0,
        yaw: 0.0,
        pitch: 1.2,
        ..EditorCamera::default()
    });
    play.update();
    let refused = agent
        .call(
            "editor.frame_capture",
            json!({"action":"start", "source":"play_window"}),
        )
        .expect_err("no play window yet");
    assert_eq!(
        refused.data.as_ref().map(|d| d["code"].clone()),
        Some(json!("capture_no_play_window"))
    );
    agent
        .app
        .world_mut()
        .insert_resource(regia_editor::play_window::PlayWindowStatus {
            open: true,
            ..Default::default()
        });
    let state = agent
        .call(
            "editor.frame_capture",
            json!({"action":"start", "source":"play_window"}),
        )
        .expect("start");
    assert_eq!(state["state"], "pending");
    regia_editor::frame_debugger::sync_play_window(agent.app.world_mut(), play.world_mut());
    regia_editor::render::render_play_window_gpu(&device, play.world_mut(), [96, 64], false)
        .expect("play window frame");
    regia_editor::frame_debugger::sync_play_window(agent.app.world_mut(), play.world_mut());
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen", "{}", state["error"]);
    assert_eq!(state["source"], "play_window");
    let opaque_meshes = state["draws"]
        .as_array()
        .expect("draws")
        .iter()
        .filter(|d| d["counted"] == "opaque" && d["index_count"] == 6)
        .count();
    let batched = state["draws"]
        .as_array()
        .expect("draws")
        .iter()
        .filter(|d| d["counted"] == "opaque" && d["indirect"] == true)
        .map(|d| d["objects"].as_array().map_or(0, Vec::len))
        .sum::<usize>();
    assert_eq!(opaque_meshes + batched, 3, "{state:#}");
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    regia_editor::frame_debugger::sync_play_window(agent.app.world_mut(), play.world_mut());
    regia_editor::render::render_play_window_gpu(&device, play.world_mut(), [96, 64], false)
        .expect("live play window frame");
    assert_eq!(
        agent
            .call("editor.frame_capture", json!({"action":"state"}))
            .expect("state")["state"],
        "idle"
    );
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// SP-17 (ADR-11559), lavapipe: capturing the exact same scene twice (across intervening live
/// frames) yields the exact same stable 16-char lowercase hex `identity` for every draw; every
/// draw within a capture has a distinct identity; `editor.frame_draw { identity }` selects that
/// draw and its entity; and hiding one entity keeps the remaining entities' draw identities
/// unchanged even though their array indices shift.
#[test]
fn draw_identity_stable_across_two_captures() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    let root = regia_test_utils::unique_temp_dir("frame-debugger-draw-identity");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::shared_headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    let material = Arc::new(regia_render::LabMaterial {
        base_color: [0.55, 0.45, 0.35, 1.0],
        double_sided: true,
        ..regia_render::LabMaterial::default()
    });
    let entities: Vec<_> = [-1.6_f32, 0.0, 1.6]
        .into_iter()
        .enumerate()
        .map(|(i, x)| {
            agent
                .app
                .world_mut()
                .spawn((
                    Transform::from_translation(regia_core::math::Vec3::new(x, 0.0, 0.0)),
                    regia_render::MeshRenderer::new(
                        Arc::new(quad(0.45 + 0.1 * i as f32)),
                        Arc::clone(&material),
                    ),
                ))
                .id()
        })
        .collect();
    agent.app.update();
    let request = PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: EditorCamera {
            target: regia_core::math::Vec3::ZERO,
            distance: 6.0,
            yaw: 0.0,
            pitch: 1.2,
            ..EditorCamera::default()
        },
        width: 96,
        height: 64,
        ids: false,
        warm_frames: 0,
        debug_view: DebugViewMode::Lit,
        reference: None,
    };
    for _ in 0..2 {
        render_pane(&device, agent.app.world_mut(), &request).expect("warm frame");
    }

    let capture_draws = |agent: &mut Agent| -> Vec<Value> {
        agent
            .call("editor.frame_capture", json!({"action":"start"}))
            .expect("start");
        render_pane(&device, agent.app.world_mut(), &request).expect("captured frame");
        let state = agent
            .call("editor.frame_capture", json!({"action":"state"}))
            .expect("state");
        assert_eq!(state["state"], "frozen", "{}", state["error"]);
        state["draws"].as_array().expect("draws array").clone()
    };

    let first = capture_draws(&mut agent);
    assert!(!first.is_empty(), "capture 1 must record draws");
    let mut first_ids = Vec::with_capacity(first.len());
    let mut first_by_entity: BTreeMap<(String, String, u64), String> = BTreeMap::new();
    for draw in &first {
        let id = draw["identity"]
            .as_str()
            .unwrap_or_else(|| panic!("missing string identity on draw: {draw}"));
        assert_eq!(id.len(), 16, "identity must be 16 hex chars: {id}");
        assert!(
            id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "identity must be lowercase hex: {id}"
        );
        first_ids.push(id.to_owned());
        if let Some(entity) = draw["entity"].as_u64() {
            let key = (
                draw["pass"].as_str().unwrap_or_default().to_owned(),
                draw["target"].as_str().unwrap_or_default().to_owned(),
                entity,
            );
            first_by_entity.insert(key, id.to_owned());
        }
    }
    let unique: BTreeSet<&str> = first_ids.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        first_ids.len(),
        "every draw in a capture must have a distinct identity: {first_ids:?}"
    );

    // Resume, advance live frames, and capture the same scene a second time.
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    for _ in 0..2 {
        render_pane(&device, agent.app.world_mut(), &request).expect("intervening live frame");
    }

    let second = capture_draws(&mut agent);
    let second_ids: Vec<String> = second
        .iter()
        .map(|draw| {
            draw["identity"]
                .as_str()
                .unwrap_or_else(|| panic!("missing string identity on capture 2 draw: {draw}"))
                .to_owned()
        })
        .collect();
    assert_eq!(
        second_ids, first_ids,
        "capturing the same scene twice must yield the same draw identities"
    );

    // Selecting a draw by its stable identity selects that draw and its entity.
    let target_entity = entities[1];
    let middle_id = first_by_entity
        .iter()
        .find_map(|((pass, _, entity), id)| {
            (pass == "forward" && *entity == target_entity.to_bits()).then_some(id.clone())
        })
        .expect("middle entity forward draw identity");
    let picked = agent
        .call("editor.frame_draw", json!({"identity": middle_id}))
        .expect("select draw by identity");
    assert_eq!(picked["identity"], middle_id);
    assert_eq!(picked["selected_entity"], target_entity.to_bits());

    // Despawning the first entity shifts array indices, yet the surviving entity's draw keeps its
    // exact same stable identity on a third capture.
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume 2");
    agent.app.world_mut().despawn(entities[0]);
    agent.app.update();
    let third = capture_draws(&mut agent);
    assert!(
        third.iter().any(|draw| {
            draw["pass"] == "forward"
                && draw["entity"] == target_entity.to_bits()
                && draw["identity"] == middle_id
        }),
        "surviving entity's draw must keep its identity after another entity is removed: {third:#?}"
    );

    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("final resume");
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// SP-17 (ADR-11559), lavapipe: draws targeting intermediate images between the public extension
/// slots (shadow cascades/atlas, depth prepass, HDR color) name their actual intermediate target
/// image and slot span rather than only a public slot.
#[test]
fn draw_target_between_public_slots() {
    use std::sync::Arc;
    let root = regia_test_utils::unique_temp_dir("frame-debugger-draw-target");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::shared_headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    // Spawn a directional light casting shadows plus a mesh entity so both shadow and depth/HDR
    // intermediate targets record draws before the first public slot (`before_blended`).
    agent.app.world_mut().spawn((
        Transform::default(),
        regia_render::DirectionalLight {
            cast_shadows: true,
            ..Default::default()
        },
    ));
    let material = Arc::new(regia_render::LabMaterial {
        base_color: [0.3, 0.65, 0.4, 1.0],
        double_sided: true,
        ..regia_render::LabMaterial::default()
    });
    let entity = agent
        .app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::ZERO),
            regia_render::MeshRenderer::new(Arc::new(quad(0.8)), material),
        ))
        .id();
    agent.app.update();
    let request = PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: EditorCamera {
            target: regia_core::math::Vec3::ZERO,
            distance: 5.0,
            yaw: 0.0,
            pitch: 1.0,
            ..EditorCamera::default()
        },
        width: 96,
        height: 64,
        ids: false,
        warm_frames: 0,
        debug_view: DebugViewMode::Lit,
        reference: None,
    };
    render_pane(&device, agent.app.world_mut(), &request).expect("warm frame");
    agent
        .call("editor.frame_capture", json!({"action":"start"}))
        .expect("start");
    render_pane(&device, agent.app.world_mut(), &request).expect("captured frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen", "{}", state["error"]);
    let draws = state["draws"].as_array().expect("draws");

    // 1. Shadow draws target intermediate shadow cascade/atlas images between frame start and
    //    `before_blended` — never exposed by any public GraphSlot checkpoint.
    let shadow_draws: Vec<&Value> = draws.iter().filter(|d| d["pass"] == "shadows").collect();
    assert!(
        !shadow_draws.is_empty(),
        "shadows pass must record draws targeting intermediate shadow maps: {draws:#?}"
    );
    for draw in &shadow_draws {
        let target = draw["target"].as_str().expect("shadow target string");
        assert!(
            target.starts_with("shadow_cascade_") || target == "shadow_atlas",
            "shadow draw must name its intermediate shadow target, got {target}: {draw}"
        );
        assert_eq!(
            draw["target_intermediate"],
            json!(true),
            "shadow target is an intermediate image: {draw}"
        );
        assert_eq!(draw["target_after_slot"], Value::Null, "{draw}");
        assert_eq!(draw["target_before_slot"], json!("before_blended"), "{draw}");
        let targets = draw["targets"]
            .as_array()
            .unwrap_or_else(|| panic!("missing targets array: {draw}"));
        assert!(
            targets.iter().any(|t| t == target),
            "targets must include primary target {target}: {draw}"
        );
    }

    // 2. Depth prepass draws target the intermediate depth image before `before_blended`.
    let depth_draws: Vec<&Value> = draws.iter().filter(|d| d["pass"] == "depth_prepass").collect();
    assert!(!depth_draws.is_empty(), "depth_prepass must record draws");
    for draw in &depth_draws {
        let target = draw["target"].as_str().expect("depth target string");
        assert!(
            target == "depth" || target == "msaa_depth",
            "unexpected depth target {target}: {draw}"
        );
        assert_eq!(draw["target_intermediate"], json!(true), "{draw}");
        assert_eq!(draw["target_before_slot"], json!("before_blended"), "{draw}");
        let targets = draw["targets"].as_array().expect("depth targets array");
        assert!(targets.iter().any(|t| t == target), "{draw}");
    }

    // 3. Forward opaque draw for our entity names its intermediate color target and attachments,
    //    not a public slot name like `after_opaque` or `frame_capture_*`.
    let entity_forward = draws
        .iter()
        .find(|d| d["pass"] == "forward" && d["entity"] == entity.to_bits())
        .unwrap_or_else(|| panic!("missing forward draw for entity: {draws:#?}"));
    let forward_target = entity_forward["target"].as_str().expect("forward target");
    assert!(
        !forward_target.starts_with("frame_capture_") && forward_target != "after_opaque",
        "forward draw must name its image target, not only a public slot: {entity_forward}"
    );
    assert_eq!(
        entity_forward["target_before_slot"],
        json!("before_blended"),
        "{entity_forward}"
    );
    let forward_targets = entity_forward["targets"]
        .as_array()
        .expect("forward targets array");
    assert!(
        forward_targets.iter().any(|t| t == forward_target),
        "{entity_forward}"
    );

    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Decodes RFC 4648 § 4 base64 (with padding) and the PNG inside it: `(width, height, RGBA8)`.
fn decode_png_base64(text: &str) -> Option<(u32, u32, Vec<u8>)> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (chunks, rest) = text.as_bytes().as_chunks::<4>();
    if !rest.is_empty() {
        return None;
    }
    for chunk in chunks {
        let pad = chunk.iter().rev().take_while(|c| **c == b'=').count();
        let mut word = 0_u32;
        for &c in &chunk[..4 - pad] {
            word = (word << 6) | value(c)?;
        }
        word <<= 6 * pad as u32;
        let three = [(word >> 16) as u8, (word >> 8) as u8, word as u8];
        bytes.extend_from_slice(&three[..3 - pad]);
    }
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut pixels = vec![0_u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    pixels.truncate(info.buffer_size());
    Some((info.width, info.height, pixels))
}

/// FNV-1a over `bytes`: a hash the test computes itself, so two readbacks compare without a file.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Two quads of different meshes side by side, lavapipe, and the pane request that frames them.
fn two_quad_scene(agent: &mut Agent) -> (Vec<Entity>, PaneRequest) {
    use std::sync::Arc;
    let material = Arc::new(regia_render::LabMaterial {
        base_color: [0.5, 0.5, 0.5, 1.0],
        double_sided: true,
        ..regia_render::LabMaterial::default()
    });
    let entities = [(-1.3_f32, 0.5_f32), (1.3, 0.6)]
        .into_iter()
        .map(|(x, half)| {
            agent
                .app
                .world_mut()
                .spawn((
                    Transform::from_translation(regia_core::math::Vec3::new(x, 0.0, 0.0)),
                    regia_render::MeshRenderer::new(Arc::new(quad(half)), Arc::clone(&material)),
                ))
                .id()
        })
        .collect();
    agent.app.update();
    let request = PaneRequest {
        pane: 0,
        kind: ViewKind::Perspective,
        camera: EditorCamera {
            target: regia_core::math::Vec3::ZERO,
            distance: 6.0,
            yaw: 0.0,
            pitch: 1.2,
            ..EditorCamera::default()
        },
        width: 96,
        height: 64,
        ids: false,
        warm_frames: 0,
        debug_view: DebugViewMode::Lit,
        reference: None,
    };
    (entities, request)
}

/// The recorded draws of graph pass `pass` that name one of `entities`, in recording order.
fn entity_draws<'a>(state: &'a Value, pass: &str, entities: &[Entity]) -> Vec<&'a Value> {
    state["draws"]
        .as_array()
        .map(|draws| {
            draws
                .iter()
                .filter(|d| d["pass"] == pass)
                .filter(|d| {
                    d["entities"].as_array().is_some_and(|named| {
                        named
                            .iter()
                            .any(|bits| entities.iter().any(|e| *bits == e.to_bits()))
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// SP-17 replay (ADR-12474), lavapipe: a capture lists the depth prepass's draws; a second capture
/// armed with one draw's stable identity replays that pass's draws up to and including it and
/// reads back its partial image. The image has the pass's depth target size; where the replayed
/// draw wrote, it equals the pass output; it holds less than the pass output (the later draw is
/// missing) and nothing the pass output lacks; and a third replay of the same identity reads back
/// the same bytes (a hash the test computes).
#[test]
fn one_pass_replays_one_draw() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = regia_test_utils::unique_temp_dir("frame-debugger-replay");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::shared_headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    let (entities, request) = two_quad_scene(&mut agent);
    for _ in 0..2 {
        render_pane(&device, agent.app.world_mut(), &request).expect("warm frame");
    }
    // Capture 1: the identities and the pass output.
    agent
        .call("editor.frame_capture", json!({"action":"start"}))
        .expect("start");
    render_pane(&device, agent.app.world_mut(), &request).expect("captured frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen", "{}", state["error"]);
    let depth = entity_draws(&state, "depth_prepass", &entities);
    assert!(
        depth.len() >= 2,
        "both quads draw in the depth prepass: {state:#}"
    );
    let first = depth[0]["identity"].as_str().expect("identity").to_owned();
    let later = depth
        .iter()
        .find(|d| d["entities"] != depth[0]["entities"])
        .and_then(|d| d["identity"].as_str())
        .expect("the other quad's depth draw")
        .to_owned();
    let pass_index = depth[0]["pass_index"].as_u64().expect("pass index");
    let row = state["passes"][pass_index as usize].clone();
    assert_eq!(row["partial_images"], "replay_on_request", "{row}");
    let pass = agent
        .call("editor.frame_pass", json!({"index": pass_index}))
        .expect("depth prepass row");
    let output = pass["targets"]
        .as_array()
        .and_then(|targets| targets.iter().find(|t| t["resource"] == "depth"))
        .and_then(|t| t["png_base64"].as_str())
        .and_then(decode_png_base64)
        .expect("the depth prepass's depth output");
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");

    let replay = |agent: &mut Agent| -> (Value, (u32, u32, Vec<u8>)) {
        let started = agent
            .call("editor.frame_capture", json!({"action":"start", "replay": first}))
            .expect("start with replay");
        assert_eq!(started["request"]["replay"], json!(first), "{started}");
        render_pane(&device, agent.app.world_mut(), &request).expect("replayed frame");
        let state = agent
            .call("editor.frame_capture", json!({"action":"state"}))
            .expect("state");
        assert_eq!(state["state"], "frozen", "{}", state["error"]);
        assert_eq!(state["replay"]["identity"], json!(first), "{}", state["replay"]);
        assert_eq!(state["replay"]["unavailable"], Value::Null, "{}", state["replay"]);
        let draw = agent
            .call("editor.frame_draw", json!({"identity": first, "select": false}))
            .expect("the replayed draw");
        assert_eq!(draw["partial_image_unavailable"], Value::Null, "{draw}");
        let image = draw["partial_image"]["png_base64"]
            .as_str()
            .and_then(decode_png_base64)
            .expect("a partial image");
        let other = agent
            .call("editor.frame_draw", json!({"identity": later, "select": false}))
            .expect("the later draw");
        assert_eq!(other["partial_image"], Value::Null, "{other}");
        assert_eq!(
            other["partial_image_unavailable"], "draw_replay_not_requested",
            "{other}"
        );
        agent
            .call("editor.frame_capture", json!({"action":"resume"}))
            .expect("resume");
        (draw, image)
    };
    let (draw, (width, height, partial)) = replay(&mut agent);
    assert_eq!((width, height), (output.0, output.1), "the target's size");
    assert_eq!(
        (
            draw["partial_image"]["width"].as_u64(),
            draw["partial_image"]["height"].as_u64()
        ),
        (Some(u64::from(width)), Some(u64::from(height)))
    );
    assert_eq!(draw["partial_image"]["resource"], "depth", "{draw}");
    assert_eq!(draw["partial_image"]["encoding"], "depth_ramp", "{draw}");
    assert_eq!(partial.len(), (width * height * 4) as usize);
    // The CPU oracle over the depth ramp (cleared far depth reads 255; the pass tests less-than,
    // so a later draw only lowers a texel): the replay wrote somewhere, matches the pass output
    // where the replayed quad is the nearest surface, and lacks the later quad.
    let (mut written, mut missing) = (0_usize, 0_usize);
    for (got, full) in partial.as_chunks::<4>().0.iter().zip(output.2.as_chunks::<4>().0) {
        assert!(
            got[0] >= full[0],
            "a partial texel nearer than the whole pass: {got:?} {full:?}"
        );
        if got[0] != 255 {
            written += 1;
        }
        if got[0] == 255 && full[0] != 255 {
            missing += 1;
        }
    }
    assert!(written > 0, "the replayed draw wrote no depth");
    assert!(missing > 0, "the partial image already holds the later draw");
    let (_, (_, _, again)) = replay(&mut agent);
    assert_eq!(
        fnv1a(&again),
        fnv1a(&partial),
        "the same draw replays to the same bytes"
    );
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// SP-17 replay (ADR-12474, ADR-14117), lavapipe: a capture armed to replay a draw of a pass
/// that has no replay (a shadow draw) reports `draw_replay_unsupported` for that draw and for
/// the pass, while the depth prepass and the forward opaque draws of the same capture can
/// replay on request.
#[test]
fn unsupported_pass_still_returns_the_code() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = regia_test_utils::unique_temp_dir("frame-debugger-replay-unsupported");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::shared_headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    agent.app.world_mut().spawn((
        Transform::default(),
        regia_render::DirectionalLight {
            cast_shadows: true,
            ..Default::default()
        },
    ));
    let (_entities, request) = two_quad_scene(&mut agent);
    for _ in 0..2 {
        render_pane(&device, agent.app.world_mut(), &request).expect("warm frame");
    }
    agent
        .call("editor.frame_capture", json!({"action":"start"}))
        .expect("start");
    render_pane(&device, agent.app.world_mut(), &request).expect("captured frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    let identity = state["draws"]
        .as_array()
        .and_then(|draws| draws.iter().find(|draw| draw["pass"] == "shadows"))
        .and_then(|draw| draw["identity"].as_str())
        .expect("a shadow draw")
        .to_owned();
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    agent
        .call(
            "editor.frame_capture",
            json!({"action":"start", "replay": identity}),
        )
        .expect("start with replay");
    render_pane(&device, agent.app.world_mut(), &request).expect("replay frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen", "{}", state["error"]);
    assert_eq!(state["replay"]["identity"], json!(identity), "{state:#}");
    assert_eq!(
        state["replay"]["unavailable"], "draw_replay_unsupported",
        "{}",
        state["replay"]
    );
    let draw = agent
        .call(
            "editor.frame_draw",
            json!({"identity": identity, "select": false}),
        )
        .expect("the shadow draw");
    assert_eq!(draw["partial_image"], Value::Null, "{draw}");
    assert_eq!(
        draw["partial_image_unavailable"], "draw_replay_unsupported",
        "{draw}"
    );
    let rows = state["passes"].as_array().expect("passes");
    let row = |name: &str| {
        rows.iter()
            .find(|r| r["name"] == name)
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(row("shadows")["partial_images"], "draw_replay_unsupported");
    assert_eq!(row("forward")["partial_images"], "replay_on_request");
    assert_eq!(row("depth_prepass")["partial_images"], "replay_on_request");
    // An identity no draw of the capture has is named as such.
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    agent
        .call(
            "editor.frame_capture",
            json!({"action":"start", "replay": "0000000000000001"}),
        )
        .expect("start with an absent identity");
    render_pane(&device, agent.app.world_mut(), &request).expect("frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(
        state["replay"]["unavailable"], "draw_replay_not_found",
        "{}",
        state["replay"]
    );
    let bad = agent
        .call("editor.frame_capture", json!({"action":"start", "replay": "XYZ"}))
        .expect_err("a malformed identity");
    assert_eq!(
        bad.data.as_ref().map(|d| d["code"].clone()),
        Some(json!("frame_draw_identity"))
    );
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// SP-17 replay (ADR-12474, ADR-14117), lavapipe: the forward pass's opaque draws replay one at
/// a time into a scratch color target. The partial image matches that draw's target name and
/// encoding, two different draws read back different bytes, and the same draw reads back the
/// same bytes. A draw the capture did not ask to replay stays `draw_replay_not_requested`.
#[test]
fn forward_opaque_replays_one_draw() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = regia_test_utils::unique_temp_dir("frame-debugger-forward-replay");
    std::fs::create_dir_all(&root).expect("project");
    let mut agent = Agent::new(&root);
    let device = regia_render::RenderDevice::shared_headless().expect("lavapipe");
    agent.app.insert_resource(device.clone());
    let (entities, request) = two_quad_scene(&mut agent);
    for _ in 0..2 {
        render_pane(&device, agent.app.world_mut(), &request).expect("warm frame");
    }
    agent
        .call("editor.frame_capture", json!({"action":"start"}))
        .expect("start");
    render_pane(&device, agent.app.world_mut(), &request).expect("captured frame");
    let state = agent
        .call("editor.frame_capture", json!({"action":"state"}))
        .expect("state");
    assert_eq!(state["state"], "frozen", "{}", state["error"]);
    let forward = entity_draws(&state, "forward", &entities);
    assert!(
        forward.len() >= 2,
        "both quads draw in the forward pass: {state:#}"
    );
    let opaque: Vec<_> = forward
        .iter()
        .copied()
        .filter(|draw| draw["counted"] == "opaque")
        .collect();
    assert!(
        opaque.len() >= 2,
        "both quads are opaque forward draws: {forward:#?}"
    );
    let first = opaque[0]["identity"].as_str().expect("identity").to_owned();
    let target = opaque[0]["target"].as_str().expect("target").to_owned();
    let later = opaque
        .iter()
        .find(|draw| draw["entities"] != opaque[0]["entities"])
        .and_then(|draw| draw["identity"].as_str())
        .expect("the other quad's forward draw")
        .to_owned();
    let pass_index = opaque[0]["pass_index"].as_u64().expect("pass index");
    let row = &state["passes"][pass_index as usize];
    assert_eq!(row["name"], "forward", "{row}");
    assert_eq!(row["partial_images"], "replay_on_request", "{row}");
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");

    let replay = |agent: &mut Agent, identity: &str| -> (Value, (u32, u32, Vec<u8>)) {
        let started = agent
            .call(
                "editor.frame_capture",
                json!({"action":"start", "replay": identity}),
            )
            .expect("start with replay");
        assert_eq!(started["request"]["replay"], json!(identity), "{started}");
        render_pane(&device, agent.app.world_mut(), &request).expect("replayed frame");
        let state = agent
            .call("editor.frame_capture", json!({"action":"state"}))
            .expect("state");
        assert_eq!(state["state"], "frozen", "{}", state["error"]);
        assert_eq!(
            state["replay"]["identity"],
            json!(identity),
            "{}",
            state["replay"]
        );
        assert_eq!(state["replay"]["unavailable"], Value::Null, "{}", state["replay"]);
        let draw = agent
            .call(
                "editor.frame_draw",
                json!({"identity": identity, "select": false}),
            )
            .expect("the replayed draw");
        assert_eq!(draw["partial_image_unavailable"], Value::Null, "{draw}");
        let image = draw["partial_image"]["png_base64"]
            .as_str()
            .and_then(decode_png_base64)
            .expect("a partial image");
        agent
            .call("editor.frame_capture", json!({"action":"resume"}))
            .expect("resume");
        (draw, image)
    };
    let (draw, (width, height, partial)) = replay(&mut agent, &first);
    let encoding = if target == "hdr_color" {
        "linear_clamp"
    } else {
        "display"
    };
    assert_eq!(draw["partial_image"]["resource"], target, "{draw}");
    assert_eq!(draw["partial_image"]["encoding"], encoding, "{draw}");
    assert_eq!(
        (
            draw["partial_image"]["width"].as_u64(),
            draw["partial_image"]["height"].as_u64()
        ),
        (Some(u64::from(width)), Some(u64::from(height)))
    );
    assert!(width > 0 && height > 0, "the scratch target has a size");
    assert_eq!(partial.len(), (width * height * 4) as usize);
    let distinct = partial
        .as_chunks::<4>()
        .0
        .windows(2)
        .any(|pair| pair[0] != pair[1]);
    assert!(distinct, "the replayed opaque draw wrote no color variation");
    agent
        .call("editor.frame_capture", json!({"action":"start", "replay": first}))
        .expect("start");
    render_pane(&device, agent.app.world_mut(), &request).expect("frame");
    let other_draw = agent
        .call("editor.frame_draw", json!({"identity": later, "select": false}))
        .expect("the later draw");
    assert_eq!(other_draw["partial_image"], Value::Null, "{other_draw}");
    assert_eq!(
        other_draw["partial_image_unavailable"], "draw_replay_not_requested",
        "{other_draw}"
    );
    agent
        .call("editor.frame_capture", json!({"action":"resume"}))
        .expect("resume");
    let (_, (_, _, later_image)) = replay(&mut agent, &later);
    assert_ne!(
        fnv1a(&later_image),
        fnv1a(&partial),
        "two different opaque draws replayed to the same bytes"
    );
    let (_, (_, _, again)) = replay(&mut agent, &first);
    assert_eq!(
        fnv1a(&again),
        fnv1a(&partial),
        "the same opaque draw replays to the same bytes"
    );
    drop(agent);
    std::fs::remove_dir_all(root).expect("cleanup");
}
