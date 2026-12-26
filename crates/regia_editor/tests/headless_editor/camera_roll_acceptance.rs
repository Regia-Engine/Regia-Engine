// SPDX-License-Identifier: MPL-2.0
//! Camera roll in written frames. A camera at the origin looks level along -Z at a wide wall whose
//! top edge is at its own height, so the edge is a horizon through the middle of the picture. A roll
//! of 30 degrees must draw that edge at 30 degrees, whichever way the roll reaches the camera: a
//! shot's `roll` track, its `rotation` keys, or `camera.set_path` followed by `render.out_start`.
//! The edge is measured in the picture. No golden image.

use super::*;
use regia_test_utils::write_atomic;

const JOB: &str = "assets/cine/horizon.render_job.ron";
const SHOTS: &str = "assets/cine/horizon.shots.ron";
const LEVEL: &str = "assets/maps/horizon.level.ron";
/// Width and height of the frames: square, so a 30 degree edge crosses every column.
const SIZE: u32 = 96;
const ROLL_DEGREES: f32 = 30.0;

const LEVEL_TEXT: &str = r#"SceneFile(format_version: 11, entities: [
    (guid: "00000000-0000-0000-0000-00000000d001", name: "Sun", components: {
        "regia_scene::transform::Transform": (translation: (0.0, 5.0, 0.0)),
        "regia_render::lights::DirectionalLight": (direction: (-0.3, -0.5, -0.8), illuminance: 100000.0),
    }),
    (guid: "00000000-0000-0000-0000-00000000d002", name: "Wall", components: {
        "regia_scene::transform::Transform": (translation: (0.0, -20.0, -10.0), scale: (80.0, 40.0, 1.0)),
        "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: ""),
    }),
    (guid: "00000000-0000-0000-0000-00000000d003", name: "Eye", components: {
        "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
        "regia_render::camera::Camera": (),
    }),
])"#;

/// One still shot at the origin looking along -Z, with `extra` camera fields.
fn shots(extra: &str) -> String {
    format!(
        r#"(version: 3, name: "horizon", fps: 30.0, shots: [
    (name: "still", duration: 1.0, camera: (
        path: (interp: Linear, keys: [(time: 0.0, position: (0.0, 0.0, 0.0))],
            look_at: Point((0.0, 0.0, -10.0))),
        fov: [(time: 0.0, value: 40.0)], {extra})),
])"#
    )
}

fn job_text() -> String {
    format!(
        r#"(version: 4, name: "horizon", shots: Some("{SHOTS}"), out: "renders",
    output: (width: Some({SIZE}), height: Some({SIZE}), fps: Some(1), hud: Some(false)),
    takes: [(name: "all", range: Whole)])"#
    )
}

fn horizon_fixture(tag: &str, extra: &str) -> Fixture {
    let fixture = Fixture::new(tag);
    std::fs::create_dir_all(fixture.0.join("assets/cine")).expect("cine folder");
    for (rel, text) in [
        (LEVEL, LEVEL_TEXT.to_string()),
        (SHOTS, shots(extra)),
        (JOB, job_text()),
    ] {
        write_atomic(&fixture.0.join(rel), text.as_bytes()).expect("fixture file");
    }
    fixture
}

/// The only `.png` below `dir`.
fn only_png(dir: &std::path::Path) -> PathBuf {
    let mut open = vec![dir.to_path_buf()];
    let mut found = Vec::new();
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(&next).unwrap_or_else(|e| panic!("{}: {e}", next.display())) {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                open.push(path);
            } else if path.extension().is_some_and(|ext| ext == "png") {
                found.push(path);
            }
        }
    }
    assert_eq!(found.len(), 1, "one frame: {found:?}");
    found.remove(0)
}

/// A frame and the hash its manifest records.
struct Frame {
    picture: image::RgbaImage,
    hash: String,
}

fn frame(fixture: &Fixture, manifest: &str, hash: impl Fn(&Value) -> &Value) -> Frame {
    let manifest: Value = serde_json::from_str(&level_text(fixture, manifest)).expect("the manifest is JSON");
    let hash = hash(&manifest)
        .as_str()
        .unwrap_or_else(|| panic!("no frame hash: {manifest}"))
        .to_string();
    let path = only_png(&fixture.0.join("renders"));
    let picture = image::open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .to_rgba8();
    assert_eq!(picture.dimensions(), (SIZE, SIZE));
    Frame { picture, hash }
}

fn lavapipe_env(icd: &str) -> [(&str, &str); 2] {
    [("VK_ICD_FILENAMES", icd), ("VK_LOADER_DRIVERS_SELECT", "*lvp*")]
}

/// The frame `--render-job` writes for a shot with the `extra` camera fields.
fn render_job_frame(icd: &str, tag: &str, extra: &str) -> Frame {
    let fixture = horizon_fixture(tag, extra);
    let mut editor = Editor::start_with(
        &fixture,
        &["--render-job", JOB, "--level", LEVEL],
        &lavapipe_env(icd),
    );
    let exit = editor.event("exit", &fixture);
    assert_eq!(
        editor.wait().code(),
        Some(0),
        "{exit}\nstderr:\n{}",
        fixture.log()
    );
    let manifest = exit["render"]["manifest"].as_str().expect("a manifest path");
    frame(&fixture, manifest, |m| &m["job"]["takes"][0]["frame_hashes"][0])
}

/// The frame `render.out_start` writes after `camera.set_path` with a roll of `degrees`.
fn set_path_frame(icd: &str, tag: &str, degrees: f32) -> Frame {
    let fixture = horizon_fixture(tag, "");
    let mut editor = Editor::start_with(&fixture, &[], &lavapipe_env(icd));
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(&mut client, "editor.open_level", json!({ "path": LEVEL }));
    call(
        &mut client,
        "camera.set_path",
        json!({
            "path": { "interp": "Linear", "keys": [{ "time": 0.0, "position": [0.0, 0.0, 0.0] }],
                "look_at": { "Point": [0.0, 0.0, -10.0] } },
            "duration": 1.0,
            "fov": [{ "time": 0.0, "value": 40.0 }],
            "roll": [{ "time": 0.0, "value": degrees }],
        }),
    );
    call(
        &mut client,
        "render.out_start",
        json!({ "out": "renders", "frames": 1, "width": SIZE, "height": SIZE, "hud": false }),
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
    let manifest = progress["manifest"]
        .as_str()
        .expect("a manifest path")
        .to_string();
    let frame = frame(&fixture, &manifest, |m| &m["frame_hashes"][0]);
    call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
    frame
}

/// The slope of the wall's top edge, in rows per column, and its row at the middle column.
///
/// The wall is one flat colour, and the sky brightens towards the horizon, so the edge is looked for from
/// the wall's side: the lowest row that is not the wall's colour any more. That row is part wall, and how
/// much of it is wall, between the row above and the wall, places the edge inside it. The slope is the
/// least-squares line through the columns' edges.
fn horizon(picture: &image::RgbaImage) -> (f32, f32) {
    let luma = |x: u32, y: u32| {
        let [r, g, b, _] = picture.get_pixel(x, y).0;
        0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
    };
    let points: Vec<(f32, f32)> = (0..SIZE)
        .map(|x| {
            let wall = luma(x, SIZE - 3);
            let row = (3..SIZE - 3)
                .rev()
                .find(|&y| (luma(x, y) - wall).abs() > 4.0)
                .unwrap_or_else(|| panic!("column {x} has no edge"));
            let sky = luma(x, row - 1);
            assert!(
                (sky - wall).abs() > 16.0,
                "column {x}: sky {sky} and wall {wall} look the same"
            );
            let covered = ((luma(x, row) - sky) / (wall - sky)).clamp(0.0, 1.0);
            (x as f32, (row + 1) as f32 - covered)
        })
        .collect();
    let count = points.len() as f32;
    let mean = points
        .iter()
        .fold((0.0, 0.0), |m, p| (m.0 + p.0 / count, m.1 + p.1 / count));
    let (mut covariance, mut variance) = (0.0, 0.0);
    for (x, y) in points {
        covariance += (x - mean.0) * (y - mean.1);
        variance += (x - mean.0).powi(2);
    }
    (covariance / variance, mean.1)
}

/// The edge of `frame` is at `degrees` within one pixel over the picture's width, through its middle.
/// A positive roll turns the camera clockwise, so the horizon turns the other way: up to the right.
fn assert_horizon(frame: &Frame, degrees: f32, what: &str) {
    let (slope, middle) = horizon(&frame.picture);
    let span = SIZE as f32;
    let (rise, expected) = (-slope * span, degrees.to_radians().tan() * span);
    let measured = (-slope).atan().to_degrees();
    assert!(
        (rise - expected).abs() <= 1.0,
        "{what}: the horizon rises {rise:.2} px over {span} px ({measured:.2} degrees), \
         expected {expected:.2} px ({degrees} degrees)"
    );
    assert!(
        (middle - span / 2.0).abs() <= 1.0,
        "{what}: the horizon crosses the middle at row {middle:.2}"
    );
}

#[test]
fn a_render_job_draws_the_roll_track_of_a_shot() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let level = render_job_frame(&icd, "roll-track-level", "roll: [(time: 0.0, value: 0.0)],");
    let rolled = render_job_frame(
        &icd,
        "roll-track-rolled",
        &format!("roll: [(time: 0.0, value: {ROLL_DEGREES:?})],"),
    );
    assert_horizon(&level, 0.0, "roll 0");
    assert_ne!(level.hash, rolled.hash, "the roll changes the frame");
    assert_horizon(&rolled, ROLL_DEGREES, "roll 30");
}

#[test]
fn a_render_job_draws_the_roll_of_rotation_keys() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    // A turn about the view axis (-Z): clockwise from behind the camera is a negative turn about +Z.
    let (sin, cos) = (-ROLL_DEGREES.to_radians() / 2.0).sin_cos();
    let rolled = render_job_frame(
        &icd,
        "roll-rotation-keys",
        &format!("rotation: [(time: 0.0, rotation: (0.0, 0.0, {sin:?}, {cos:?}))],"),
    );
    assert_horizon(&rolled, ROLL_DEGREES, "rotation keys");
}

#[test]
fn render_out_start_draws_the_roll_of_camera_set_path() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let level = set_path_frame(&icd, "roll-set-path-level", 0.0);
    let rolled = set_path_frame(&icd, "roll-set-path-rolled", ROLL_DEGREES);
    assert_horizon(&level, 0.0, "set_path roll 0");
    assert_ne!(level.hash, rolled.hash, "the roll changes the frame");
    assert_horizon(&rolled, ROLL_DEGREES, "set_path roll 30");
}
