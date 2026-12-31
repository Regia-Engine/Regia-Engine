// SPDX-License-Identifier: MPL-2.0
//! Video motion capture in the editor: the agent method, the job's cancel, the refusals and the
//! window.

use super::*;
use crate::agent_ext::EditorProject;
use crate::editor_jobs::EditorJobs;

/// A world with an empty project.
fn project(label: &str) -> (World, regia_test_utils::TempDir) {
    let root = regia_test_utils::TempDir::new(label);
    std::fs::create_dir_all(root.path().join("assets")).expect("assets");
    let mut world = World::new();
    world.insert_resource(EditorProject {
        root: Some(root.path().to_path_buf()),
    });
    (world, root)
}

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = methods().remove(0);
    handler(world, &params)
}

fn reason(result: Result<Value, RpcError>) -> String {
    let error = result.expect_err("a refusal");
    error
        .data
        .as_ref()
        .and_then(|data| data["reason"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Every file and folder under `dir`.
fn entries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_method_writes_the_sample_walk_and_reports_it() {
    let (mut world, root) = project("mocap-method");
    let reply = call(
        &mut world,
        json!({ "sample": true, "name": "walk", "out_dir": "assets/clips", "wait": true }),
    )
    .expect("import");
    assert_eq!(reply["done"], json!(true), "{reply}");
    let result = &reply["result"];
    assert_eq!(result["cancelled"], json!(false), "{reply}");
    let clips = result["clips"].as_array().expect("clips");
    assert_eq!(result["count"], json!(clips.len()), "{reply}");
    let mut written = entries(&root.path().join("assets/clips"));
    written.sort();
    assert_eq!(written, ["walk.cooked"], "one clip and no staging folder");
    let report = &result["report"];
    assert!(report["frames_used"].as_u64().is_some_and(|n| n > 0), "{report}");
    assert!(report["confidence"].as_f64().is_some_and(|c| c > 0.5), "{report}");
    assert_eq!(report["gaps_long"], json!([]), "{report}");
    assert!(clips[0]["foot_slide_m"].is_number(), "{reply}");
    assert!(world.resource::<VideoMocap>().job().is_none());
}

#[test]
fn a_preview_writes_nothing_and_opens_the_window_when_asked() {
    let (mut world, root) = project("mocap-preview");
    let reply = call(&mut world, json!({ "sample": true, "show": true, "wait": true })).expect("preview");
    assert_eq!(reply["result"]["count"], json!(0), "{reply}");
    assert_eq!(entries(root.path()), ["assets"]);
    assert!(entries(&root.path().join("assets")).is_empty());
    let state = world.resource::<VideoMocap>();
    assert!(state.open);
    let finished = state.finished.as_ref().expect("a result to show");
    assert_eq!(finished.form.source, PointSource::Sample);
    assert_eq!(
        state.preview_skeleton().expect("skeleton").len(),
        finished.character.skeleton.len()
    );
}

#[test]
fn a_cancelled_job_ends_as_cancelled_and_leaves_no_file() {
    let (mut world, root) = project("mocap-cancel");
    let form = ImportForm {
        source: PointSource::Sample,
        out_dir: "assets/clips".into(),
        ..ImportForm::default()
    };
    // The request is made before the first look at the outcome. The worker may already have
    // passed its last check, in which case the whole set is written.
    let id = start(&mut world, &form, true).expect("start");
    let job = world.resource::<EditorJobs>().get(&id).expect("job").clone();
    cancel(&world);
    wait(&mut world);
    let left = entries(&root.path().join("assets/clips"));
    let result = world
        .resource::<VideoMocap>()
        .last_result
        .clone()
        .expect("a result");
    if result["cancelled"] == json!(true) {
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(job.state().name(), "cancelled");
    } else {
        assert_eq!(left, ["sample_walk.cooked"]);
        assert_eq!(job.state().name(), "done");
    }
    assert!(world.resource::<VideoMocap>().job().is_none());
}

#[test]
fn only_one_import_runs_at_a_time() {
    let (mut world, _root) = project("mocap-busy");
    let form = ImportForm {
        source: PointSource::Sample,
        ..ImportForm::default()
    };
    // A worker that ends when it is cancelled stands in for a long import.
    let job = WorkerJob::spawn(
        &mut world,
        JOB_KIND,
        JOB_KIND,
        "long".into(),
        "mocap-test",
        |cx| {
            while !cx.cancelled() {
                std::thread::yield_now();
            }
            Err(MocapError::Cancelled)
        },
    )
    .expect("worker");
    let character = RetargetRig::builtin("demo").expect("demo");
    world.insert_resource(VideoMocap {
        running: Some(Running {
            job,
            form: form.clone(),
            character,
        }),
        ..VideoMocap::default()
    });
    assert_eq!(reason(call(&mut world, json!({ "sample": true }))), "mocap_busy");
    cancel(&world);
    wait(&mut world);
    start(&mut world, &form, false).expect("free again");
    wait(&mut world);
}

#[test]
fn bad_requests_are_refused_by_name() {
    let (mut world, root) = project("mocap-refusals");
    std::fs::write(root.path().join("assets/bad.json"), "{ \"format\": 3 }").expect("file");
    std::fs::write(root.path().join("assets/clip.webm"), b"not a video").expect("file");
    for (params, code) in [
        (json!({}), "mocap_bad_request"),
        (
            json!({ "sample": true, "keypoints": "a.json" }),
            "mocap_bad_request",
        ),
        (json!({ "keypoints": 3 }), "mocap_bad_request"),
        (json!({ "sample": true, "person": "nobody" }), "mocap_bad_request"),
        (
            json!({ "sample": true, "person": { "time": 1.0 } }),
            "mocap_bad_request",
        ),
        (json!({ "sample": true, "solver": "Best" }), "mocap_bad_request"),
        (
            json!({ "network": "movenet-singlepose-lightning" }),
            "mocap_bad_request",
        ),
        (json!({ "sample": true, "height": 9.0 }), "mocap_performer"),
        (json!({ "sample": true, "max_gap": -1.0 }), "mocap_setting"),
        (json!({ "sample": true, "smooth_hz": 0.0 }), "mocap_setting"),
        (
            json!({ "sample": true, "character": "assets/none.glb" }),
            "mocap_bad_character",
        ),
        (
            json!({ "sample": true, "out_dir": "../clips" }),
            "path_outside_project",
        ),
        (json!({ "keypoints": "../points.json" }), "path_outside_project"),
    ] {
        assert_eq!(reason(call(&mut world, params.clone())), code, "{params}");
    }
    // Errors found by the worker end the job and are kept for the window.
    let reply = call(
        &mut world,
        json!({ "keypoints": "assets/bad.json", "wait": true }),
    )
    .expect("job");
    let code = reply["result"]["error"]["code"].as_str().unwrap_or_default();
    assert!(code.starts_with("mocap_"), "{reply}");
    let state = world.resource::<VideoMocap>();
    assert_eq!(state.error.as_ref().map(|e| e.code.as_str()), Some(code));
    assert!(state.finished.is_none());
}

#[test]
fn a_request_that_names_no_setting_uses_the_window_defaults() {
    let form = form_of(&json!({ "keypoints": "shots/run.take1.json" })).expect("form");
    let expected = ImportForm {
        keypoints: "shots/run.take1.json".into(),
        ..ImportForm::default()
    };
    assert_eq!(form, expected);
    assert_eq!(form.clip_name(), "run");
}

/// The texts a headless frame draws.
fn drawn_text(shapes: &[egui::epaint::ClippedShape]) -> String {
    fn collect(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    for clipped in shapes {
        collect(&clipped.shape, &mut out);
    }
    out
}

#[test]
fn the_window_shows_the_result_and_says_nothing_is_uploaded() {
    let (mut world, _root) = project("mocap-window");
    call(&mut world, json!({ "sample": true, "show": true, "wait": true })).expect("preview");
    let ctx = egui::Context::default();
    let mut text = String::new();
    for _ in 0..3 {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| ui::show_window(ui.ctx(), &mut world));
        output.textures_delta.clear();
        text = drawn_text(&output.shapes);
    }
    for wanted in [
        "not uploaded anywhere",
        "Detected points",
        "Result",
        "frames used",
    ] {
        assert!(text.contains(wanted), "{wanted:?} is not in the window:\n{text}");
    }
}
