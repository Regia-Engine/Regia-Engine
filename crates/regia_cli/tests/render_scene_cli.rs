// SPDX-License-Identifier: MPL-2.0
//! `regia render --camera`, `--request` and `--serve` (ADR-16819, `book/agents/scene-render.md`): a
//! scene, a camera move and output settings in, frames or a video out, from the command line and over
//! the local URL.

use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;

use serde_json::{Value, json};

const SCENE: &str = "assets/levels/room.level.ron";
const SHOTS: &str = "assets/cine/pass.shots.ron";

/// A lit cube on a plane.
const LEVEL: &str = r#"SceneFile(
    format_version: 11,
    entities: [
        (guid: "00000000-0000-0000-0000-00000000a001", name: "Cube", components: {
            "regia_scene::transform::Transform": (translation: (0.0, 0.5, 0.0)),
            "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: ""),
        }),
        (guid: "00000000-0000-0000-0000-00000000a002", name: "Floor", components: {
            "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0), scale: (8.0, 1.0, 8.0)),
            "regia_render::runtime::MeshSource": (mesh: "builtin:plane", material: ""),
        }),
    ],
    resources: {},
)"#;

/// Two seconds past the cube.
const MOVE: &str = r#"(version: 1, shots: [(name: "pass", duration: 2.0, camera: (path: (interp: Linear, keys: [
    (time: 0.0, position: (-2.0, 1.5, 4.0)),
    (time: 2.0, position: (2.0, 1.5, 4.0)),
], look_at: Point((0.0, 0.5, 0.0)))))])"#;

fn project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(&format!("scene-render-cli-{tag}"));
    for (path, text) in [(SCENE, LEVEL), (SHOTS, MOVE)] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        regia_test_utils::write_atomic(&file, text.as_bytes()).expect("fixture");
    }
    root
}

fn regia(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["render", "--project"])
        .arg(root)
        .args(args)
        .output()
        .expect("run regia render")
}

/// Whether the host lacks a GPU adapter. The probe device opens once per process: concurrent device
/// creation and drop can live-lock the NVIDIA driver (ADR-1439).
fn no_gpu() -> bool {
    static MISSING: OnceLock<bool> = OnceLock::new();
    let missing = *MISSING.get_or_init(|| regia_render::RenderDevice::headless().is_err());
    if missing {
        eprintln!("SKIP: no headless GPU adapter");
    }
    missing
}

fn files_with(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_with(&path, extension));
        } else if path.extension().is_some_and(|e| e == extension) {
            found.push(path);
        }
    }
    found.sort();
    found
}

fn write_request(root: &Path, request: &Value) -> String {
    let file = root.join("request.json");
    regia_test_utils::write_atomic(&file, request.to_string().as_bytes()).expect("request");
    file.display().to_string()
}

#[test]
fn a_camera_move_renders_its_frames_into_the_project() {
    if no_gpu() {
        return;
    }
    let root = project("frames");
    let out = regia(
        &root,
        &[
            "--camera",
            SHOTS,
            "--level",
            SCENE,
            "--out-dir",
            "renders/pass",
            "--width",
            "48",
            "--height",
            "32",
            "--fps",
            "10",
            "--end",
            "3",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let manifest = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        Path::new(&manifest).is_file(),
        "stdout names the manifest: {out:?}"
    );
    assert!(Path::new(&manifest).starts_with(root.canonicalize().expect("root").join("renders/pass")));
    let frames = files_with(&root.join("renders/pass"), "png");
    assert_eq!(frames.len(), 3, "{frames:?}");
    let pictures: Vec<Vec<u8>> = frames
        .iter()
        .map(|frame| std::fs::read(frame).expect("frame"))
        .collect();
    assert_ne!(pictures[0], pictures[1], "the camera moves between frames");
    assert_ne!(pictures[1], pictures[2], "the camera moves between frames");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_video_request_writes_a_playable_file() {
    use regia_media::container::{Demuxer, MkvDemuxer};
    if no_gpu() {
        return;
    }
    let root = project("video");
    let request = write_request(
        &root,
        &json!({
            "scene": SCENE,
            "camera": SHOTS,
            "name": "pass",
            "out": "renders/video",
            "output": {
                "width": 64, "height": 48, "fps": 10, "format": "webm",
                "encode": { "threads": 1, "speed": 10, "keyframe_interval": 6 },
            },
            "end": 6,
        }),
    );
    let out = regia(&root, &["--request", &request]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let videos = files_with(&root.join("renders/video"), "webm");
    assert_eq!(videos.len(), 1, "{videos:?}");
    let bytes = std::fs::read(&videos[0]).expect("video");
    regia_media::validate(Cursor::new(&bytes)).expect("the video passes the media validator");
    let mut demuxer = MkvDemuxer::open(Cursor::new(bytes)).expect("a WebM file");
    let track = demuxer
        .probe()
        .expect("probe")
        .video_track()
        .expect("a video track")
        .number;
    let mut packets = 0;
    while let Some(packet) = demuxer.next_packet().expect("packet") {
        packets += usize::from(packet.track == track);
    }
    assert_eq!(packets, 6, "one packet per frame");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn paths_outside_the_project_are_refused_before_anything_renders() {
    let root = project("outside");
    for request in [
        json!({ "scene": SCENE, "camera": SHOTS, "out": "../scene-render-escape" }),
        json!({ "scene": "../room.level.ron", "camera": SHOTS }),
        json!({ "scene": SCENE, "camera": "../pass.shots.ron" }),
    ] {
        let file = write_request(&root, &request);
        let out = regia(&root, &["--request", &file]);
        assert_eq!(out.status.code(), Some(2), "{request}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("path_outside_project"), "{request}: {stderr}");
    }
    assert!(!root.join("renders").exists());
    assert!(
        !root
            .parent()
            .expect("parent")
            .join("scene-render-escape")
            .exists()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_request_without_a_scene_or_with_a_missing_one_is_refused() {
    let root = project("no-scene");
    let out = regia(&root, &["--camera", SHOTS]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("scene_render_invalid"));
    let out = regia(
        &root,
        &["--camera", SHOTS, "--level", "assets/levels/gone.level.ron"],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("scene_render_not_found"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_dry_run_prints_the_plan_and_writes_nothing() {
    let root = project("dry");
    let out = regia(
        &root,
        &["--camera", SHOTS, "--level", SCENE, "--fps", "10", "--dry-run"],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let plan: Value = serde_json::from_slice(&out.stdout).expect("a JSON plan");
    assert_eq!((&plan["frames"], &plan["name"]), (&json!(20), &json!("pass")));
    assert_eq!(plan["out"], "renders/pass");
    assert!(!root.join("renders").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_scene_with_a_mesh_it_cannot_draw_fails_by_name() {
    if no_gpu() {
        return;
    }
    let root = project("bad-mesh");
    let level = LEVEL.replace("builtin:cube", "assets/meshes/gone.gltf");
    regia_test_utils::write_atomic(&root.join(SCENE), level.as_bytes()).expect("level");
    let out = regia(
        &root,
        &[
            "--camera", SHOTS, "--level", SCENE, "--width", "48", "--height", "32", "--end", "1",
        ],
    );
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("scene_mesh_not_found") && stderr.contains("gone.gltf"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_network_address_is_refused_and_leaves_no_token_behind() {
    let root = project("remote");
    let out = regia(&root, &["--serve", "0.0.0.0:0"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("--allow-remote"));
    let agent = regia_agent::endpoint::agent_dir(&root);
    assert!(!agent.join("render_http_token").exists());
    assert!(!agent.join("render_http.json").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// The service process; killed when the test ends, also when it fails.
struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One request; returns the status code and the body.
fn call(addr: &str, token: &str, method: &str, path: &str, body: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("send");
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).expect("reply");
    let head = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a reply head");
    let status = String::from_utf8_lossy(&reply[..head])
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status code");
    (status, reply[head + 4..].to_vec())
}

#[test]
fn the_url_renders_a_request_and_returns_its_frames() {
    if no_gpu() {
        return;
    }
    let root = project("serve");
    let mut service = Service(
        Command::new(env!("CARGO_BIN_EXE_regia"))
            .args(["render", "--project"])
            .arg(&root)
            .arg("--serve")
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the service"),
    );
    // The service prints its URL once it listens and has written its advertisement.
    let mut log = BufReader::new(service.0.stderr.take().expect("stderr"));
    let mut line = String::new();
    while !line.contains("scene renders on") {
        line.clear();
        assert_ne!(
            log.read_line(&mut line).expect("log"),
            0,
            "the service ended early"
        );
    }
    // Keeps the pipe drained while the service logs.
    let drain = std::thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));

    let agent = regia_agent::endpoint::agent_dir(&root.canonicalize().expect("root"));
    let advert: Value =
        serde_json::from_slice(&std::fs::read(agent.join("render_http.json")).expect("advert"))
            .expect("JSON");
    let url = advert["url"].as_str().expect("url");
    let addr = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .expect("host")
        .to_string();
    let token = std::fs::read_to_string(advert["token_file"].as_str().expect("token file")).expect("token");
    let token = token.trim();

    let request = json!({
        "scene": SCENE, "camera": SHOTS, "out": "renders/url", "end": 2,
        "output": { "width": 48, "height": 32, "fps": 10 },
    });
    let (status, body) = call(&addr, "wrong", "POST", "/v1/renders", &request.to_string());
    assert_eq!(status, 401, "{}", String::from_utf8_lossy(&body));
    let (status, body) = call(&addr, token, "POST", "/v1/renders", &request.to_string());
    assert_eq!(status, 202, "{}", String::from_utf8_lossy(&body));
    let mut render: Value = serde_json::from_slice(&body).expect("JSON");
    let path = format!("/v1/renders/{}", render["id"]);
    while matches!(
        render["status"].as_str(),
        Some("queued" | "running" | "cancelling")
    ) {
        // Every poll is a new connection: without a pause a slow render uses up the local ports.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let (status, body) = call(&addr, token, "GET", &path, "");
        assert_eq!(status, 200);
        render = serde_json::from_slice(&body).expect("JSON");
    }
    assert_eq!(render["status"], "done", "{render}");
    let names: Vec<&str> = render["files"]
        .as_array()
        .expect("files")
        .iter()
        .filter_map(|file| file["name"].as_str())
        .filter(|name| name.ends_with(".png"))
        .collect();
    assert_eq!(names.len(), 2, "{render}");
    let (status, picture) = call(&addr, token, "GET", &format!("{path}/files/{}", names[0]), "");
    assert_eq!(status, 200);
    assert!(picture.starts_with(b"\x89PNG"), "a PNG comes back");
    drop(service);
    let _ = drain.join();
    let _ = std::fs::remove_dir_all(&root);
}
