// SPDX-License-Identifier: MPL-2.0
//! The exposure, camera and setup calls of a `.render_job.ron` (v5) in the path-shot host. Each field
//! must draw what a client gets by doing the same thing itself, so every check compares frame hashes:
//! a job's `exposure_ev` against `render.out_start` after the exposure call, a job's `camera` against a
//! level that has only that camera, and a job's `setup` against the `exposure_ev` it sets. No golden
//! image.

use super::*;
use regia_test_utils::write_atomic;

const JOB: &str = "assets/cine/setup.render_job.ron";
const LEVEL: &str = "assets/maps/setup.level.ron";
const SIZE: (u32, u32) = (64, 48);

fn camera(guid: u32, name: &str, x: f32) -> String {
    format!(
        r#"(guid: "00000000-0000-0000-0000-00000000e0{guid:02}", name: "{name}", components: {{
            "regia_scene::transform::Transform": (translation: ({x:?}, 0.0, 4.0)),
            "regia_render::camera::Camera": (),
        }}),"#
    )
}

/// A lit cube at the origin with `cameras` in front of it.
fn level(cameras: &str) -> String {
    format!(
        r#"SceneFile(format_version: 11, entities: [
        (guid: "00000000-0000-0000-0000-00000000e001", name: "Sun", components: {{
            "regia_scene::transform::Transform": (translation: (0.0, 5.0, 0.0)),
            "regia_render::lights::DirectionalLight": (direction: (-0.4, -0.8, -0.45), illuminance: 20000.0),
        }}),
        (guid: "00000000-0000-0000-0000-00000000e002", name: "Cube", components: {{
            "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
            "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: ""),
        }}),
        {cameras}
    ])"#
    )
}

/// A one-frame job from the level's own camera, with `extra` job fields.
fn job(extra: &str) -> String {
    let (width, height) = SIZE;
    format!(
        r#"(version: 5, name: "setup", out: "renders", {extra}
    output: (width: Some({width}), height: Some({height}), hud: Some(false)),
    takes: [(name: "all", range: Frames(start: 0, end: 1))])"#
    )
}

fn setup_fixture(tag: &str, cameras: &str, extra: &str) -> Fixture {
    let fixture = Fixture::new(tag);
    std::fs::create_dir_all(fixture.0.join("assets/cine")).expect("cine folder");
    for (rel, text) in [(LEVEL, level(cameras)), (JOB, job(extra))] {
        write_atomic(&fixture.0.join(rel), text.as_bytes()).expect("fixture file");
    }
    fixture
}

fn lavapipe_env(icd: &str) -> [(&str, &str); 2] {
    [("VK_ICD_FILENAMES", icd), ("VK_LOADER_DRIVERS_SELECT", "*lvp*")]
}

fn hash_in(fixture: &Fixture, manifest: &Value, pick: impl Fn(&Value) -> &Value) -> String {
    let path = manifest.as_str().expect("a manifest path");
    let manifest: Value = serde_json::from_str(&level_text(fixture, path)).expect("the manifest is JSON");
    pick(&manifest)
        .as_str()
        .unwrap_or_else(|| panic!("no frame hash: {manifest}"))
        .to_string()
}

/// The exit line and exit code of the job with the `extra` fields.
fn run_job(icd: &str, tag: &str, cameras: &str, extra: &str) -> (Fixture, Value, Option<i32>) {
    let fixture = setup_fixture(tag, cameras, extra);
    let mut editor = Editor::start_with(
        &fixture,
        &["--render-job", JOB, "--level", LEVEL],
        &lavapipe_env(icd),
    );
    let exit = editor.event("exit", &fixture);
    let code = editor.wait().code();
    (fixture, exit, code)
}

/// The hash of the frame the job with the `extra` fields writes.
fn job_hash(icd: &str, tag: &str, cameras: &str, extra: &str) -> String {
    let (fixture, exit, code) = run_job(icd, tag, cameras, extra);
    assert_eq!(code, Some(0), "{exit}\nstderr:\n{}", fixture.log());
    hash_in(&fixture, &exit["render"]["manifest"], |m| {
        &m["job"]["takes"][0]["frame_hashes"][0]
    })
}

/// The hash of the frame `render.out_start` writes after the exposure call with `ev`.
fn out_start_hash(icd: &str, tag: &str, cameras: &str, ev: f32) -> String {
    let fixture = setup_fixture(tag, cameras, "");
    let mut editor = Editor::start_with(&fixture, &[], &lavapipe_env(icd));
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(&mut client, "editor.open_level", json!({ "path": LEVEL }));
    call(
        &mut client,
        "render.set_exposure_settings",
        json!({ "auto_exposure": false, "use_physical_camera": false, "exposure_ev": ev }),
    );
    call(
        &mut client,
        "render.out_start",
        json!({ "out": "renders", "frames": 1, "width": SIZE.0, "height": SIZE.1, "hud": false }),
    );
    let started = std::time::Instant::now();
    let progress = loop {
        let progress = call(&mut client, "render.out_progress", json!({}));
        match progress["status"].as_str() {
            Some("done") => break progress,
            Some("failed" | "cancelled") => panic!("{progress}\nstderr:\n{}", fixture.log()),
            _ => {}
        }
        assert!(started.elapsed() < HANG_BOUND, "{progress}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let hash = hash_in(&fixture, &progress["manifest"], |m| &m["frame_hashes"][0]);
    call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    hash
}

#[test]
fn a_job_exposure_draws_what_out_start_draws_after_the_exposure_call() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let eye = camera(3, "Eye", 0.0);
    let called = out_start_hash(&icd, "job-exposure-call", &eye, 12.0);
    let job = job_hash(&icd, "job-exposure-12", &eye, "exposure_ev: Some(12.0),");
    assert_eq!(job, called, "the job's exposure is the exposure call's");
    let darker = job_hash(&icd, "job-exposure-15", &eye, "exposure_ev: Some(15.0),");
    assert_ne!(job, darker, "another exposure is another picture");
    // The same exposure through a setup call.
    let setup = job_hash(
        &icd,
        "job-exposure-setup",
        &eye,
        r#"setup: [(method: "render.set_exposure_settings", params: {
            "auto_exposure": false, "use_physical_camera": false, "exposure_ev": 12.0 })],"#,
    );
    assert_eq!(setup, called, "a setup call does what the client's call does");
}

#[test]
fn a_job_camera_draws_the_named_level_camera() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let (front, side) = (camera(3, "Front", 0.0), camera(4, "Side", 1.5));
    let both = format!("{front}\n{side}");
    let exposure = "exposure_ev: Some(12.0),";
    let alone = |tag: &str, camera: &str| job_hash(&icd, tag, camera, exposure);
    let (only_front, only_side) = (alone("job-camera-front", &front), alone("job-camera-side", &side));
    assert_ne!(only_front, only_side);
    for (tag, name, expected) in [
        ("job-camera-pick-front", "Name(\"Front\")", &only_front),
        ("job-camera-pick-side", "Name(\"Side\")", &only_side),
        (
            "job-camera-pick-guid",
            "Guid(\"00000000-0000-0000-0000-00000000e004\")",
            &only_side,
        ),
    ] {
        let picked = job_hash(&icd, tag, &both, &format!("{exposure} camera: Some({name}),"));
        assert_eq!(&picked, expected, "{name}");
    }
}

#[test]
fn a_job_with_a_bad_camera_or_setup_call_exits_two() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let eye = camera(3, "Eye", 0.0);
    for (tag, extra, code) in [
        (
            "job-camera-missing",
            r#"camera: Some(Name("Nobody")),"#,
            "render_job_unbound",
        ),
        (
            "job-camera-not-one",
            r#"camera: Some(Name("Cube")),"#,
            "render_job_no_camera",
        ),
        (
            "job-setup-unknown",
            r#"setup: [(method: "render.no_such_method")],"#,
            "render_job_setup_failed",
        ),
        (
            "job-setup-refused",
            r#"setup: [(method: "render.set_exposure_settings", params: {"exposure_ev": "bright"})],"#,
            "render_job_setup_failed",
        ),
        (
            "job-setup-nested",
            r#"setup: [(method: "render.out_start", params: {"out": "renders", "frames": 1})],"#,
            "render_job_invalid",
        ),
    ] {
        let (fixture, exit, status) = run_job(&icd, tag, &eye, extra);
        assert_eq!(exit["render"]["code"], code, "{tag}: {exit}");
        assert_eq!(status, Some(2), "{tag}: {exit}\nstderr:\n{}", fixture.log());
        assert!(!fixture.0.join("renders").exists(), "{tag}: nothing was rendered");
    }
}
