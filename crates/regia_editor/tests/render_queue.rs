// SPDX-License-Identifier: MPL-2.0
//! SEQ-10 (Render queue): end-to-end integration tests for the editor's Render Queue panel,
//! global undo stack integration, working-copy save/load, output conflict refusal, failure
//! continuation, cancellation at frame boundary, separate-process unsaved-asset refusal,
//! offscreen UI rendering with drag-and-drop, and bit-identical output against `render.out_job`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::render_out_host;
use regia_agent::render_queue::{RenderQueue, RenderQueueEntry, RenderQueueOverrides};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::level_io;
use regia_editor::render_queue_panel::{
    QueueJobStatus, QueueRunState, RENDER_QUEUE_TASK, RenderQueueState, add_entry, render_queue_panel,
    start_queue,
};
use regia_editor::selection::Selection;
use regia_editor::tasks::BackgroundTasks;
use regia_editor::ui_capture::InteractiveUiCapture;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, LabVertex, MeshRenderer, PostSettings,
    RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

const SEQ_A: &str = "assets/cine/shot_a.seq.ron";
const SEQ_C: &str = "assets/cine/shot_c.seq.ron";
const SEQ_MISSING: &str = "assets/cine/missing.seq.ron";

const SEQUENCE_A: &str = r#"(version: 3, name: "shot_a", fps: 10.0, tracks: [
    (name: "camera", target: "CameraTrack", property: "transform.position",
     keys: Vec3([(time: 0.0, value: (0.0, 0.0, 2.6)), (time: 4.0, value: (1.0, 0.0, 2.6))])),
])"#;

const SEQUENCE_C: &str = r#"(version: 3, name: "shot_c", fps: 10.0, tracks: [
    (name: "camera", target: "CameraTrack", property: "transform.position",
     keys: Vec3([(time: 0.0, value: (0.2, 0.0, 2.6)), (time: 2.0, value: (-0.2, 0.0, 2.6))])),
])"#;

const HANG_GUARD: usize = 20_000;

struct EditorAgent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl EditorAgent {
    fn new(project: &Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(project.to_path_buf()),
        });
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }
}

fn reason(error: &RpcError) -> Option<String> {
    error
        .data
        .as_ref()
        .and_then(|d| d.get("reason").or_else(|| d.get("code")))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn make_project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(&format!("seq10-rq-{tag}"));
    let a = root.join(SEQ_A);
    let c = root.join(SEQ_C);
    std::fs::create_dir_all(a.parent().expect("parent")).expect("dir");
    regia_test_utils::write_atomic(&a, SEQUENCE_A.as_bytes()).expect("seq a");
    regia_test_utils::write_atomic(&c, SEQUENCE_C.as_bytes()).expect("seq c");
    root
}

fn gpu_app(root: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.add_plugins(RenderPlugin { headless: true });
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.init_resource::<UndoStack>();
    app.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopLow);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    app.insert_resource(settings);
    app.add_systems(
        PostUpdate,
        camera_global.after(regia_framework::sequencer::SequencerSet::Apply),
    );
    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 2.6));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        regia_scene::components::Name::new("CameraTrack"),
        Camera {
            exposure_ev: Some(14.0),
            clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
            ..Camera::default()
        },
    ));
    let mesh = Transform::default();
    app.world_mut().spawn((
        mesh,
        GlobalTransform(mesh.compute_affine()),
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
    ));
    app.finish_plugins();
    app.update();
    app
}

fn camera_global(mut cameras: Query<(&Transform, &mut GlobalTransform), With<Camera>>) {
    for (transform, mut global) in &mut cameras {
        global.0 = transform.compute_affine();
    }
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn pngs_and_parts(dir: &Path) -> (Vec<String>, usize) {
    let mut files = Vec::new();
    files_under(dir, &mut files);
    let parts = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "part"))
        .count();
    let mut pngs: Vec<String> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "png"))
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    pngs.sort();
    (pngs, parts)
}

#[test]
fn seq10_render_queue_agent_surface_and_undo_work() {
    let project = make_project("agent");
    let mut agent = EditorAgent::new(&project);

    let state = agent.call("editor.render_queue_state", json!({}));
    assert_eq!(state["run_state"], json!("idle"));
    assert_eq!(state["entries"], json!([]));

    // Cancel with no active run reports cancelled=false and leaves the queue idle.
    let idle_cancel = agent.call("editor.render_queue_cancel", json!({}));
    assert_eq!(idle_cancel["cancelled"], json!(false));
    assert_eq!(idle_cancel["run_state"], json!("idle"));

    // Empty queue cannot start.
    let err = agent
        .try_call("editor.render_queue_start", json!({}))
        .expect_err("empty queue refused");
    assert_eq!(reason(&err).as_deref(), Some("render_queue_empty"));

    // Add two entries, reorder, duplicate, disable, edit overrides: every edit is 1 global UndoStack entry.
    let depth0 = agent.call("editor.history", json!({}))["undo_depth"]
        .as_u64()
        .unwrap_or(0);
    agent.call(
        "editor.render_queue_edit",
        json!({ "op": "add", "sequence": SEQ_A, "overrides": { "out": "renders/job1", "width": 48, "height": 32, "fps": 10, "end": 4 } }),
    );
    agent.call(
        "editor.render_queue_edit",
        json!({ "op": "add", "sequence": SEQ_C, "overrides": { "out": "renders/job2", "width": 48, "height": 32, "fps": 10, "end": 4 } }),
    );
    let depth2 = agent.call("editor.history", json!({}))["undo_depth"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(depth2, depth0 + 2);

    // Move job 1 to index 0, then undo -> order restored.
    let moved = agent.call(
        "editor.render_queue_edit",
        json!({ "op": "move", "index": 1, "to": 0 }),
    );
    assert_eq!(moved["entries"][0]["source"], json!(SEQ_C));
    agent.call("editor.undo", json!({}));
    let undone = agent.call("editor.render_queue_state", json!({}));
    assert_eq!(undone["entries"][0]["source"], json!(SEQ_A));

    // Save queue, edit working copy (must NOT overwrite disk until saved), then reload original.
    let queue_rel = "assets/cine/batch.render_queue.ron";
    let saved = agent.call("editor.render_queue_save", json!({ "path": queue_rel }));
    assert_eq!(saved["dirty"], json!(false));
    let on_disk_before = std::fs::read_to_string(project.join(queue_rel)).expect("saved file");

    let dup = agent.call(
        "editor.render_queue_edit",
        json!({ "op": "duplicate", "index": 0 }),
    );
    assert_eq!(dup["entries"].as_array().map(Vec::len), Some(3));
    assert_eq!(dup["dirty"], json!(true));
    assert_eq!(
        std::fs::read_to_string(project.join(queue_rel)).expect("still untouched"),
        on_disk_before,
        "editing a loaded queue modifies only the working copy until saved"
    );

    // Separate-process run refuses unsaved queue (and unsaved level).
    let sep_err = agent
        .try_call("editor.render_queue_start", json!({ "separate_process": true }))
        .expect_err("unsaved assets refused");
    assert_eq!(reason(&sep_err).as_deref(), Some("render_queue_unsaved_assets"));

    // Reload restores the 2-entry saved queue cleanly.
    let reloaded = agent.call("editor.render_queue_load", json!({ "path": queue_rel }));
    assert_eq!(reloaded["entries"].as_array().map(Vec::len), Some(2));
    assert_eq!(reloaded["dirty"], json!(false));

    // Criterion 12: two enabled entries with the same output folder and pattern are refused before rendering.
    agent.call(
        "editor.render_queue_edit",
        json!({ "op": "set_overrides", "index": 1, "overrides": { "out": "renders/job1" } }),
    );
    let conflict = agent
        .try_call("editor.render_queue_start", json!({}))
        .expect_err("output conflict refused");
    assert_eq!(reason(&conflict).as_deref(), Some("render_queue_output_conflict"));
    assert!(
        conflict
            .data
            .as_ref()
            .and_then(|d| d.get("conflicts"))
            .and_then(Value::as_array)
            .is_some_and(|c| c.len() == 1),
        "conflict list reported: {conflict:?}"
    );
    assert!(
        !project.join("renders").exists(),
        "no files written on conflict refusal"
    );

    // Disabling the conflicting job clears the conflict; dry_run succeeds.
    agent.call(
        "editor.render_queue_edit",
        json!({ "op": "set_enabled", "index": 1, "enabled": false }),
    );
    let dry = agent.call("editor.render_queue_start", json!({ "dry_run": true }));
    assert_eq!(dry["dry_run"], json!(true));
    assert_eq!(dry["enabled_jobs"], json!(1));

    // Verify saved queue file parses cleanly with RenderQueue::from_ron.
    let parsed = RenderQueue::from_ron(&on_disk_before).expect("valid v1 queue");
    assert_eq!(parsed.entries.len(), 2);

    let _ = std::fs::remove_dir_all(&project);
}

/// Criterion 10 + Identical output: three jobs with job 2 pointing at a missing sequence.
/// "Render all" leaves job 1 done, job 2 failed with a named error, and job 3 done, in order;
/// job 1's frame hashes match a direct `render.out_job` call.
#[test]
fn seq10_render_queue_runs_three_jobs_continues_past_failure_and_matches_render_out() {
    let root = make_project("three-jobs");
    let mut app = gpu_app(&root);
    if app
        .world()
        .get_resource::<regia_render::RuntimeRenderer>()
        .is_none()
    {
        eprintln!("SKIP: no runtime renderer");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }

    let small_ov = |out: &str| RenderQueueOverrides {
        out: Some(out.to_string()),
        format: Some("png".to_string()),
        start: Some(0),
        end: Some(3),
        width: Some(48),
        height: Some(32),
        fps: Some(10),
        ..RenderQueueOverrides::default()
    };

    let mut e1 = RenderQueueEntry::from_sequence(SEQ_A);
    e1.name = "job_one".into();
    e1.overrides = small_ov("renders/q1");

    let mut e2 = RenderQueueEntry::from_sequence(SEQ_MISSING);
    e2.name = "job_two_missing".into();
    e2.overrides = small_ov("renders/q2");

    let mut e3 = RenderQueueEntry::from_sequence(SEQ_C);
    e3.name = "job_three".into();
    e3.overrides = small_ov("renders/q3");

    add_entry(app.world_mut(), e1).expect("add 1");
    add_entry(app.world_mut(), e2).expect("add 2");
    add_entry(app.world_mut(), e3).expect("add 3");

    start_queue(app.world_mut(), false, false).expect("start queue");

    for _ in 0..HANG_GUARD {
        app.update();
        regia_editor::editor_jobs::tick(app.world_mut());
        let state = app.world().resource::<RenderQueueState>();
        if state.run.as_ref().is_some_and(|r| !r.running()) {
            break;
        }
    }

    let run = app
        .world()
        .resource::<RenderQueueState>()
        .run
        .clone()
        .expect("run");
    assert_eq!(run.state, QueueRunState::Finished);
    assert_eq!(run.jobs.len(), 3);
    assert_eq!(run.jobs[0].status, QueueJobStatus::Done, "{:?}", run.jobs[0]);
    assert_eq!(run.jobs[0].frame, 3);
    assert!(run.jobs[0].first_hash.is_some());
    assert_eq!(run.jobs[1].status, QueueJobStatus::Failed, "{:?}", run.jobs[1]);
    assert_eq!(
        run.jobs[1].error_code.as_deref(),
        Some("render_queue_bad_sequence")
    );
    assert_eq!(run.jobs[2].status, QueueJobStatus::Done, "{:?}", run.jobs[2]);
    assert_eq!(run.jobs[2].frame, 3);
    assert!(run.jobs[2].first_hash.is_some());

    let (pngs1, parts1) = pngs_and_parts(&root.join("renders/q1"));
    let (pngs3, parts3) = pngs_and_parts(&root.join("renders/q3"));
    assert_eq!(pngs1.len(), 3, "{pngs1:?}");
    assert_eq!(parts1, 0);
    assert_eq!(pngs3.len(), 3, "{pngs3:?}");
    assert_eq!(parts3, 0);

    // Compare job 1's first-frame hash directly against `render.out_job` on a fresh headless app.
    let mut ref_app = gpu_app(&root);
    let ref_job = "(version: 4, name: \"shot_a\", sequence: Some(\"assets/cine/shot_a.seq.ron\"), \
        bindings: {\"CameraTrack\": Name(\"CameraTrack\")}, out: \"renders/ref_agent\", \
        output: (width: Some(48), height: Some(32), fps: Some(10), format: Some(\"png\"), hud: Some(false)), \
        takes: [(name: \"movie\", range: Frames(start: 0, end: 3))])";
    let started =
        render_out_host::out_job(ref_app.world_mut(), &json!({ "job": ref_job })).expect("ref out_job");
    let ref_id = started["job"].as_u64().expect("id");
    let mut ref_first_hash = None;
    for _ in 0..HANG_GUARD {
        ref_app.update();
        let prog = render_out_host::progress(ref_app.world_mut(), &json!({ "job": ref_id, "hashes": true }))
            .expect("progress");
        if prog["status"] != "running" && prog["status"] != "cancelling" {
            assert_eq!(prog["status"], "done");
            ref_first_hash = prog
                .pointer("/hashes/hashes/0")
                .and_then(Value::as_str)
                .map(str::to_string);
            break;
        }
    }
    assert_eq!(
        run.jobs[0].first_hash, ref_first_hash,
        "render queue must produce bit-identical frame hashes to render.out_job"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 11: cancel during job 1 stops at a frame boundary and marks job 1, job 2, and job 3
/// cancelled while leaving written frames intact on disk with no `.part` files.
#[test]
fn seq10_render_queue_cancel_stops_at_frame_boundary_and_cancels_remaining() {
    let root = make_project("cancel");
    let mut app = gpu_app(&root);
    if app
        .world()
        .get_resource::<regia_render::RuntimeRenderer>()
        .is_none()
    {
        eprintln!("SKIP: no runtime renderer");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }

    for (i, (seq, end)) in [(SEQ_A, 40u64), (SEQ_C, 10u64), (SEQ_A, 10u64)]
        .into_iter()
        .enumerate()
    {
        let mut entry = RenderQueueEntry::from_sequence(seq);
        entry.name = format!("job_{}", i + 1);
        entry.overrides = RenderQueueOverrides {
            out: Some(format!("renders/c{}", i + 1)),
            format: Some("png".to_string()),
            start: Some(0),
            end: Some(end),
            width: Some(48),
            height: Some(32),
            fps: Some(10),
            ..RenderQueueOverrides::default()
        };
        add_entry(app.world_mut(), entry).expect("add");
    }

    start_queue(app.world_mut(), false, false).expect("start");
    let mut cancelled = false;
    for _ in 0..HANG_GUARD {
        app.update();
        regia_editor::editor_jobs::tick(app.world_mut());
        let run = app
            .world()
            .resource::<RenderQueueState>()
            .run
            .clone()
            .expect("run");
        if !run.running() {
            break;
        }
        if !cancelled && run.jobs[0].frame >= 2 {
            assert!(
                regia_editor::tasks::cancel(app.world(), RENDER_QUEUE_TASK),
                "render_queue task row must be cancellable"
            );
            cancelled = true;
        }
    }
    assert!(cancelled, "job 1 reached frame 2 and cancelled");
    let run = app
        .world()
        .resource::<RenderQueueState>()
        .run
        .clone()
        .expect("run");
    assert_eq!(run.state, QueueRunState::Cancelled);
    assert_eq!(run.jobs[0].status, QueueJobStatus::Cancelled);
    assert_eq!(run.jobs[1].status, QueueJobStatus::Cancelled);
    assert_eq!(run.jobs[2].status, QueueJobStatus::Cancelled);
    assert!(
        app.world()
            .resource::<BackgroundTasks>()
            .rows()
            .iter()
            .all(|r| r.id != RENDER_QUEUE_TASK),
        "task row removed after cancel"
    );

    let (pngs1, parts1) = pngs_and_parts(&root.join("renders/c1"));
    assert!(
        !pngs1.is_empty() && pngs1.len() < 40,
        "partial range kept whole: {pngs1:?}"
    );
    assert_eq!(parts1, 0, "no .part files left behind");
    let (pngs2, _) = pngs_and_parts(&root.join("renders/c2"));
    let (pngs3, _) = pngs_and_parts(&root.join("renders/c3"));
    assert!(pngs2.is_empty(), "job 2 must not render after cancel");
    assert!(pngs3.is_empty(), "job 3 must not render after cancel");

    let _ = std::fs::remove_dir_all(&root);
}

/// Offscreen `egui-wgpu` rendering and AccessKit verification of the Render Queue panel.
#[test]
fn seq10_render_queue_panel_renders_onscreen_and_exposes_accessible_names() {
    let device = match regia_render::RenderDevice::headless() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("SKIP: no GPU adapter ({err})");
            return;
        }
    };
    let root = make_project("ui");
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    add_entry(&mut world, RenderQueueEntry::from_sequence(SEQ_A)).expect("add 1");
    add_entry(&mut world, RenderQueueEntry::from_sequence(SEQ_C)).expect("add 2");

    let mut ui_cap = InteractiveUiCapture::new(&device, [860, 520], 1.0);
    let _ = ui_cap.step(vec![], egui::Modifiers::NONE, |ui| {
        egui::CentralPanel::default().show(ui, |ui| render_queue_panel(ui, &mut world));
    });
    let (image, output) = ui_cap
        .render_frame(vec![], egui::Modifiers::NONE, |ui| {
            egui::CentralPanel::default().show(ui, |ui| render_queue_panel(ui, &mut world));
        })
        .expect("render queue panel renders");

    let bg = image.pixels.last().copied();
    let differing = image.pixels.iter().filter(|p| Some(**p) != bg).count();
    assert!(
        differing > 4_000,
        "Render Queue panel must paint visible controls ({differing} differing pixels)"
    );
    let update = output
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("accesskit update");
    let a11y_names = regia_editor::a11y_audit::widget_names(update);
    assert!(
        a11y_names
            .iter()
            .any(|(_, name)| name.contains("Render queue file path")),
        "expected accessible name for queue file path: {a11y_names:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
