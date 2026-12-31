// SPDX-License-Identifier: MPL-2.0
//! The path-shot host (ADR-16650): `regia-editor --headless --render-job FILE --level LEVEL` draws a
//! camera path over an authored level and exits. Each test starts the real editor process and checks
//! what a program that starts it relies on: the ready line, the endpoint file, the exit code, the
//! exit line and the shot files. The picture checks compare a level with a cube against the same
//! level without it, so a host that skips the level's authored meshes fails. No golden image.

use super::*;
use regia_test_utils::write_atomic;

const JOB: &str = "assets/cine/path.render_job.ron";
const LEVEL: &str = "assets/maps/cube.level.ron";
const EMPTY_LEVEL: &str = "assets/maps/empty.level.ron";
/// Frames of the one-second path at the job's rate.
const FRAMES: usize = 4;
const SIZE: (u32, u32) = (48, 32);

/// The camera slides from in front of the cube to 40 m beside it, looking down -Z all the way.
const SHOTS: &str = r#"(version: 3, name: "path", fps: 30.0, shots: [
    (name: "slide", duration: 1.0, camera: (
        path: (interp: Linear, keys: [
            (time: 0.0, position: (0.0, 0.0, 4.0)),
            (time: 1.0, position: (40.0, 0.0, 4.0)),
        ], look_at: Track([
            (time: 0.0, position: (0.0, 0.0, 0.0)),
            (time: 1.0, position: (40.0, 0.0, 0.0)),
        ])),
        fov: [(time: 0.0, value: 40.0)])),
])"#;
const JOB_TEXT: &str = r#"(version: 2, name: "path", shots: Some("assets/cine/path.shots.ron"),
    out: "renders", output: (width: Some(48), height: Some(32), fps: Some(4), hud: Some(false)),
    takes: [(name: "all", range: Whole)])"#;

/// A level with a light, a cube behind the camera (a level with nothing to draw does not render), and a
/// unit cube at the origin when `cube`; no camera entity.
fn level(cube: bool) -> String {
    let cube = if cube {
        r#"(guid: "00000000-0000-0000-0000-00000000c002", name: "Cube", components: {
            "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
            "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: ""),
        }),"#
    } else {
        ""
    };
    format!(
        r#"SceneFile(format_version: 11, entities: [
        (guid: "00000000-0000-0000-0000-00000000c001", name: "Sun", components: {{
            "regia_scene::transform::Transform": (translation: (0.0, 5.0, 0.0)),
            "regia_render::lights::DirectionalLight": (direction: (-0.4, -0.8, -0.45), illuminance: 100000.0),
        }}),
        (guid: "00000000-0000-0000-0000-00000000c003", name: "Marker", components: {{
            "regia_scene::transform::Transform": (translation: (0.0, 0.0, 100.0)),
            "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: ""),
        }}),
        {cube}
    ])"#
    )
}

/// A project with both levels, the shots and the job.
fn path_fixture(tag: &str) -> Fixture {
    let fixture = Fixture::new(tag);
    std::fs::create_dir_all(fixture.0.join("assets/cine")).expect("cine folder");
    for (rel, text) in [
        (LEVEL, level(true)),
        (EMPTY_LEVEL, level(false)),
        ("assets/cine/path.shots.ron", SHOTS.to_string()),
        (JOB, JOB_TEXT.to_string()),
    ] {
        write_atomic(&fixture.0.join(rel), text.as_bytes()).expect("fixture file");
    }
    fixture
}

fn endpoint_file(fixture: &Fixture) -> PathBuf {
    fixture.0.join(".regia/agent/endpoint.json")
}

/// The one-shot run of `level` on lavapipe: its ready line, exit line and decoded frames.
struct Run {
    ready: Value,
    exit: Value,
    frames: Vec<image::RgbaImage>,
}

fn run_path(fixture: &Fixture, icd: &str, level: &str) -> Run {
    let mut editor = Editor::start_with(
        fixture,
        &["--render-job", JOB, "--level", level],
        &[("VK_ICD_FILENAMES", icd), ("VK_LOADER_DRIVERS_SELECT", "*lvp*")],
    );
    let ready = editor.event("ready", fixture);
    let exit = editor.event("exit", fixture);
    assert_eq!(
        editor.wait().code(),
        Some(0),
        "{exit}\nstderr:\n{}",
        fixture.log()
    );
    let frames = (0..FRAMES)
        .map(|frame| {
            let path = fixture.0.join(format!("renders/all/all_{frame:06}.png"));
            let picture = image::open(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
                .to_rgba8();
            assert_eq!(picture.dimensions(), SIZE, "{}", path.display());
            picture
        })
        .collect();
    Run { ready, exit, frames }
}

/// The largest channel difference at the picture's centre.
fn centre_difference(a: &image::RgbaImage, b: &image::RgbaImage) -> u8 {
    let (x, y) = (SIZE.0 / 2, SIZE.1 / 2);
    let (a, b) = (a.get_pixel(x, y).0, b.get_pixel(x, y).0);
    (0..3).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0)
}

#[test]
fn the_path_shot_host_writes_the_shots_of_a_level_and_exits_zero() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = path_fixture("path-shot-host");
    let before = level_text(&fixture, LEVEL);
    let run = run_path(&fixture, &icd, LEVEL);

    assert_eq!(run.ready["adapter"]["device_type"], "cpu", "{}", run.ready);
    assert_eq!(
        run.ready["endpoint"],
        endpoint_file(&fixture).display().to_string(),
        "the ready line names the endpoint file of the project"
    );
    assert!(
        run.ready["pid"].is_u64() && run.ready["url"].is_string(),
        "{}",
        run.ready
    );

    assert_eq!(run.exit["cause"], "render_job", "{}", run.exit);
    assert_eq!(run.exit["status"], 0);
    let render = &run.exit["render"];
    assert_eq!(render["status"], "done", "{render}");
    assert_eq!(render["file"], JOB);
    assert_eq!(render["level"], LEVEL);
    assert_eq!(render["written"], FRAMES);
    assert!(render["code"].is_null(), "{render}");
    let manifest = render["manifest"].as_str().expect("a manifest path");
    let manifest: Value =
        serde_json::from_str(&level_text(&fixture, manifest)).expect("the manifest is JSON");
    assert_eq!(manifest["job"]["takes"][0]["written"], FRAMES, "{manifest}");

    assert!(
        !endpoint_file(&fixture).exists(),
        "the endpoint file goes with the process"
    );
    assert_eq!(level_text(&fixture, LEVEL), before, "a render saves no document");

    // The level's authored mesh is in the picture, and the path carries the camera past it.
    let empty = run_path(&fixture, &icd, EMPTY_LEVEL);
    let cube = centre_difference(&run.frames[0], &empty.frames[0]);
    assert!(
        cube > 24,
        "the cube is not in the first frame (difference {cube})"
    );
    let moved = centre_difference(&run.frames[0], &run.frames[FRAMES - 1]);
    assert!(
        moved > 24,
        "the camera did not leave the cube (difference {moved})"
    );
}

#[test]
fn a_running_path_shot_host_answers_on_its_advertised_endpoint() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = path_fixture("path-shot-endpoint");
    // Long enough that the job still runs when the client asks.
    let long = JOB_TEXT.replace("fps: Some(4)", "fps: Some(240)");
    write_atomic(&fixture.0.join(JOB), long.as_bytes()).expect("long job");
    let mut editor = Editor::start_with(
        &fixture,
        &["--render-job", JOB, "--level", LEVEL],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    let status = call(&mut client, "editor.headless_status", json!({}));
    assert_eq!(status["headless"], true, "{status}");
    call(&mut client, "agent.shutdown", json!({ "save": false }));
    let exit = editor.event("exit", &fixture);
    assert_eq!(exit["render"]["status"], "cancelled", "{exit}");
    assert_eq!(
        editor.wait().code(),
        Some(4),
        "{exit}\nstderr:\n{}",
        fixture.log()
    );
    assert!(!endpoint_file(&fixture).exists());
}

/// A one-shot render has no document to recover: a lost device ends it with its own exit code
/// instead of the editor's save and restart (ADR-16809), which would render the job again.
#[test]
fn a_path_shot_host_that_loses_its_device_exits_five_without_a_restart() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let env = [
        ("VK_ICD_FILENAMES", icd.as_str()),
        ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
    ];
    for kind in ["loss", "panic"] {
        let fixture = path_fixture(&format!("path-shot-device-{kind}"));
        // Long enough that the job still runs when the device goes.
        let long = JOB_TEXT.replace("fps: Some(4)", "fps: Some(240)");
        write_atomic(&fixture.0.join(JOB), long.as_bytes()).expect("long job");
        let before = level_text(&fixture, LEVEL);
        let mut editor = Editor::start_with(&fixture, &["--render-job", JOB, "--level", LEVEL], &env);
        editor.event("ready", &fixture);
        let mut client = connect(&fixture);
        call(&mut client, "editor.gpu_loss_test", json!({ "kind": kind }));
        drop(client);
        let exit = editor.event("exit", &fixture);
        assert_eq!(exit["cause"], "render_job", "{kind}: {exit}");
        assert_eq!(exit["render"]["status"], "failed", "{kind}: {exit}");
        assert_eq!(exit["render"]["code"], "device_lost", "{kind}: {exit}");
        assert_eq!(
            editor.wait().code(),
            Some(5),
            "{kind}: {exit}\nstderr:\n{}",
            fixture.log()
        );
        assert_eq!(
            level_text(&fixture, LEVEL),
            before,
            "{kind}: no document is saved"
        );
        assert!(
            !endpoint_file(&fixture).exists(),
            "{kind}: the endpoint file is gone"
        );
    }
}

/// Runs with `flags` and answers the exit line and code.
fn refused(fixture: &Fixture, flags: &[&str], env: &[(&str, &str)]) -> (Value, Option<i32>) {
    let mut editor = Editor::start_with(fixture, flags, env);
    let exit = editor.event("exit", fixture);
    (exit, editor.wait().code())
}

#[test]
fn a_host_without_an_adapter_exits_five() {
    let fixture = path_fixture("path-shot-no-adapter");
    let flags = ["--render-job", JOB, "--level", LEVEL];
    let absent = fixture.0.join("absent_icd.json").display().to_string();
    let no_gpu = [&["--no-gpu"], &flags[..]].concat();
    let mut runs = vec![refused(&fixture, &no_gpu, &[])];
    if cfg!(target_os = "linux") {
        let no_driver = [
            ("VK_ICD_FILENAMES", absent.as_str()),
            ("VK_DRIVER_FILES", absent.as_str()),
            ("WGPU_BACKEND", "vulkan"),
            ("VK_LOADER_DRIVERS_SELECT", "*absent*"),
        ];
        runs.push(refused(&fixture, &flags, &no_driver));
    }
    for (exit, code) in runs {
        assert_eq!(code, Some(5), "{exit}\nstderr:\n{}", fixture.log());
        assert_eq!(exit["render"]["code"], "editor_headless", "{exit}");
        assert_eq!(exit["render"]["status"], "failed", "{exit}");
    }
    assert!(!fixture.0.join("renders").exists(), "nothing was rendered");
    assert!(!endpoint_file(&fixture).exists());
}

#[test]
fn bad_input_exits_two_and_names_the_problem() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = path_fixture("path-shot-bad-input");
    let unreadable = "assets/cine/broken.render_job.ron";
    write_atomic(&fixture.0.join(unreadable), b"(version: 2, name: ").expect("broken job");
    let env = [
        ("VK_ICD_FILENAMES", icd.as_str()),
        ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
    ];
    for (job, level, code) in [
        (
            "assets/cine/absent.render_job.ron",
            LEVEL,
            "render_job_unreadable",
        ),
        (JOB, "assets/maps/absent.level.ron", "level_not_found"),
    ] {
        let (exit, status) = refused(&fixture, &["--render-job", job, "--level", level], &env);
        assert_eq!(status, Some(2), "{exit}\nstderr:\n{}", fixture.log());
        assert_eq!(exit["status"], 2);
        assert_eq!(exit["render"]["code"], code, "{exit}");
        assert!(exit["render"]["message"].is_string(), "{exit}");
    }
    let (exit, status) = refused(&fixture, &["--render-job", unreadable, "--level", LEVEL], &env);
    assert_eq!(status, Some(2), "{exit}");
    assert!(exit["render"]["code"].is_string(), "{exit}");
    assert!(!fixture.0.join("renders").exists(), "nothing was rendered");
}

#[test]
fn a_render_flag_without_its_value_or_its_job_exits_two() {
    let fixture = path_fixture("path-shot-usage");
    for flags in [
        &["--render-job"][..],
        &["--level", LEVEL][..],
        &["--render-job", JOB, "--level"][..],
    ] {
        let mut editor = Editor::start_with(&fixture, flags, &[]);
        // `--project DIR` follows these flags, so a trailing one has no value.
        assert_eq!(editor.wait().code(), Some(2), "{flags:?}: {}", fixture.log());
    }
}

#[test]
fn a_level_with_only_terrain_and_a_light_renders() {
    const TERRAIN_LEVEL: &str = "assets/maps/ground.level.ron";
    const SUN: &str = r#"SceneFile(format_version: 11, entities: [
        (guid: "00000000-0000-0000-0000-00000000c001", name: "Sun", components: {
            "regia_scene::transform::Transform": (translation: (0.0, 5.0, 0.0)),
            "regia_render::lights::DirectionalLight": (direction: (-0.4, -0.8, -0.45), illuminance: 100000.0),
        }),
    ])"#;
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = path_fixture("path-shot-terrain-only");
    // Level over the terrain from above its near edge: the far edge is a horizon.
    let shots = SHOTS
        .replace("(0.0, 0.0, 4.0)", "(0.0, 8.0, 40.0)")
        .replace("(40.0, 0.0, 4.0)", "(10.0, 8.0, 40.0)")
        .replace("(0.0, 0.0, 0.0)", "(0.0, 8.0, 0.0)")
        .replace("(40.0, 0.0, 0.0)", "(10.0, 8.0, 0.0)");
    write_atomic(&fixture.0.join("assets/cine/path.shots.ron"), shots.as_bytes()).expect("shots");
    write_atomic(&fixture.0.join(TERRAIN_LEVEL), SUN.as_bytes()).expect("terrain level");

    // The editor cooks a flat terrain and names it in the level.
    let mut editor = Editor::start(&fixture);
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(&mut client, "editor.open_level", json!({ "path": TERRAIN_LEVEL }));
    let made = call(
        &mut client,
        "editor.terrain_create",
        json!({ "name": "ground", "size": 129, "cell_size": 1.0, "height_range": [0.0, 64.0],
            "layers": ["ground"] }),
    );
    assert_eq!(made["loaded"], true, "{made}");
    call(&mut client, "editor.save_level", json!({}));
    call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    assert!(
        !level_text(&fixture, TERRAIN_LEVEL).contains("MeshSource"),
        "the level has no mesh"
    );

    let run = run_path(&fixture, &icd, TERRAIN_LEVEL);
    assert_eq!(run.exit["render"]["written"], FRAMES, "{}", run.exit);
    let (x, top, bottom) = (SIZE.0 / 2, 1, SIZE.1 - 2);
    for (index, frame) in run.frames.iter().enumerate() {
        let (sky, ground) = (frame.get_pixel(x, top).0, frame.get_pixel(x, bottom).0);
        let difference = (0..3).map(|c| sky[c].abs_diff(ground[c])).max().unwrap_or(0);
        assert!(
            difference > 16,
            "frame {index} shows no terrain: sky {sky:?}, ground {ground:?}"
        );
        assert!(
            ground[..3].iter().any(|&c| c > 8),
            "frame {index}: the terrain is black ({ground:?})"
        );
    }
}
