// SPDX-License-Identifier: MPL-2.0
//! The URL of the headless scene render service (ADR-16819) over plain sockets: it refuses a missing
//! token, an oversized request, a non-loopback bind nobody allowed and an output path outside the
//! roots; a slow client meets the deadline; a finished render's files, and only those, are served.
//!
//! No GPU: the tests play the worker's side of the board themselves.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regia_agent::render_http::{RenderHttpConfig, RenderHttpError, RenderHttpServer};
use regia_agent::scene_render::{RenderOutcome, rendered_files};
use regia_agent::transport::TransportLimits;
use serde_json::{Value, json};

const TOKEN: &str = "a-token-of-this-launch";

/// A deadline that should pass during the test.
const SHORT: Duration = Duration::from_millis(100);

/// How long a test waits for an answer before it fails.
const PATIENCE: Duration = Duration::from_secs(30);

fn project(tag: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(root.join("assets/levels")).expect("levels");
    std::fs::write(root.join("assets/levels/yard.level.ron"), "SceneFile()").expect("level");
    root
}

fn service(root: &Path, change: impl FnOnce(&mut RenderHttpConfig)) -> RenderHttpServer {
    let mut config = RenderHttpConfig::new(root.to_path_buf(), TOKEN.to_string());
    change(&mut config);
    RenderHttpServer::bind(config).expect("bound")
}

fn request() -> Value {
    json!({
        "scene": "assets/levels/yard.level.ron",
        "camera": { "shots": [{ "name": "push", "duration": 0.5, "camera": { "path": {
            "interp": "Linear",
            "keys": [
                { "time": 0.0, "position": [0.0, 1.0, 4.0] },
                { "time": 0.5, "position": [0.0, 1.0, 3.0] },
            ],
            "look_at": { "Point": [0.0, 0.0, 0.0] },
        } } }] },
        "name": "yard",
        "output": { "width": 32, "height": 18, "fps": 10 },
    })
}

/// A connection whose reads give up after [`PATIENCE`].
fn connect(server: &RenderHttpServer) -> TcpStream {
    let stream = TcpStream::connect(server.addr()).expect("connected");
    stream.set_read_timeout(Some(PATIENCE)).expect("read timeout");
    stream
}

/// The status, the head and the body of the answer on `stream`.
fn answer(mut stream: TcpStream) -> (u16, String, Vec<u8>) {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).expect("an answer, then the end");
    let end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a whole head")
        + 4;
    let head = String::from_utf8(bytes[..end].to_vec()).expect("ASCII head");
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("a status");
    (status, head, bytes[end..].to_vec())
}

fn send(
    server: &RenderHttpServer,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> (u16, String, Vec<u8>) {
    let mut stream = connect(server);
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {}\r\n{headers}\r\n{body}",
        server.addr()
    )
    .expect("sent");
    answer(stream)
}

/// A request with the token and, for a `POST`, the JSON headers.
fn call(server: &RenderHttpServer, method: &str, path: &str, body: &str) -> (u16, Value) {
    let mut headers = format!("Authorization: Bearer {TOKEN}\r\n");
    if method == "POST" {
        headers.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    let (status, _, bytes) = send(server, method, path, &headers, body);
    (status, serde_json::from_slice(&bytes).expect("a JSON body"))
}

fn reason(body: &Value) -> &str {
    body["error"]["reason"].as_str().unwrap_or_default()
}

#[test]
fn a_missing_or_wrong_token_is_refused_on_every_path() {
    let server = service(&project("render-http-token"), |_| {});
    for path in ["/v1/renders", "/v1/renders/1", "/nothing"] {
        let (status, head, body) = send(&server, "GET", path, "", "");
        assert_eq!(status, 401, "{path}");
        assert!(head.contains("WWW-Authenticate: Bearer"), "{head}");
        let body: Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(reason(&body), "unauthorized");
    }
    let (status, ..) = send(
        &server,
        "GET",
        "/v1/renders",
        "Authorization: Bearer wrong\r\n",
        "",
    );
    assert_eq!(status, 401);
    assert_eq!(call(&server, "GET", "/v1/renders", "").0, 200);
    assert_eq!(call(&server, "GET", "/nothing", "").0, 404);
    assert_eq!(call(&server, "PUT", "/v1/renders", "").0, 405);
}

#[test]
fn a_foreign_page_cannot_use_the_loopback_service() {
    let server = service(&project("render-http-origin"), |_| {});
    let auth = format!("Authorization: Bearer {TOKEN}\r\n");
    let (status, ..) = send(
        &server,
        "GET",
        "/v1/renders",
        &format!("{auth}Origin: https://example.com\r\n"),
        "",
    );
    assert_eq!(status, 403);
    let mut stream = connect(&server);
    write!(
        stream,
        "GET /v1/renders HTTP/1.1\r\nHost: example.com\r\n{auth}\r\n"
    )
    .expect("sent");
    assert_eq!(answer(stream).0, 403, "a name rebound to 127.0.0.1");
}

#[test]
fn an_oversized_request_is_refused_before_its_body() {
    let server = service(&project("render-http-size"), |config| config.max_body = 64);
    let (status, body) = call(&server, "POST", "/v1/renders", &"x".repeat(65));
    assert_eq!((status, reason(&body)), (413, "body_too_large"));
    // The length alone is enough: no body follows this head.
    let headers = format!(
        "Authorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 99999999\r\n"
    );
    assert_eq!(send(&server, "POST", "/v1/renders", &headers, "").0, 413);
    let long = format!("X-Pad: {}\r\n", "x".repeat(20 * 1024));
    assert_eq!(send(&server, "GET", "/v1/renders", &long, "").0, 431);
    assert!(server.board().list().is_empty());
}

#[test]
fn a_bind_off_loopback_needs_the_explicit_switch() {
    let root = project("render-http-bind");
    let mut config = RenderHttpConfig::new(root, TOKEN.to_string());
    config.addr = ([0, 0, 0, 0], 0).into();
    let refused = RenderHttpServer::bind(config.clone()).err();
    assert!(
        matches!(refused, Some(RenderHttpError::NotLoopback(_))),
        "{refused:?}"
    );
    config.allow_remote = true;
    let server = RenderHttpServer::bind(config).expect("allowed");
    assert_ne!(server.addr().port(), 0);
}

#[test]
fn an_output_path_outside_the_roots_is_refused() {
    let root = project("render-http-out");
    let server = service(&root, |_| {});
    for out in ["../elsewhere", "renders/../../elsewhere"] {
        let mut body = request();
        body["out"] = json!(out);
        let (status, answer) = call(&server, "POST", "/v1/renders", &body.to_string());
        assert_eq!((status, reason(&answer)), (400, "path_outside_project"), "{out}");
    }
    assert!(server.board().list().is_empty(), "nothing was queued");
}

#[test]
fn a_slow_client_meets_the_deadline_and_gives_its_slot_back() {
    let root = project("render-http-slow");
    let server = service(&root, |config| {
        config.limits = TransportLimits {
            handshake: SHORT,
            request_read: SHORT,
            ..TransportLimits::default()
        };
    });
    // Half a head.
    let mut stream = connect(&server);
    stream.write_all(b"GET /v1/ren").expect("sent");
    let (status, _, body) = answer(stream);
    let body: Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!((status, reason(&body)), (408, "request_read_timeout"));
    assert_eq!(server.stats().counts().request_read_closed, 1);
}

#[test]
fn a_body_that_stops_meets_the_read_deadline() {
    let root = project("render-http-slow-body");
    let server = service(&root, |config| {
        config.limits = TransportLimits {
            request_read: SHORT,
            ..TransportLimits::default()
        };
    });
    let headers =
        format!("Authorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n");
    let (status, _, body) = send(&server, "POST", "/v1/renders", &headers, "{\"scene\":");
    let body: Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!((status, reason(&body)), (408, "request_read_timeout"));
    assert_eq!(server.stats().counts().request_read_closed, 1);
    assert!(server.board().list().is_empty());
}

#[test]
fn a_client_over_the_cap_is_told_why() {
    let root = project("render-http-cap");
    let server = service(&root, |config| {
        config.limits = TransportLimits {
            max_connections: 1,
            ..TransportLimits::default()
        };
    });
    // Holds the only slot: the listener accepts in order, so the second client is over the cap.
    let first = connect(&server);
    let second = connect(&server);
    let (status, _, body) = answer(second);
    let body: Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!((status, reason(&body)), (503, "too_many_connections"));
    drop(first);
}

#[test]
fn a_render_is_queued_followed_and_its_files_fetched() {
    let root = project("render-http-files");
    let server = service(&root, |_| {});
    let (status, queued) = call(&server, "POST", "/v1/renders", &request().to_string());
    assert_eq!(status, 202, "{queued}");
    assert_eq!(
        (&queued["status"], &queued["frames"]),
        (&json!("queued"), &json!(5))
    );
    let url = queued["url"].as_str().expect("url").to_string();
    let (status, busy) = call(&server, "POST", "/v1/renders", &request().to_string());
    assert_eq!((status, reason(&busy)), (409, "output_busy"));

    let job = server.board().next().expect("the queued render");
    job.progress(2);
    let (_, running) = call(&server, "GET", &url, "");
    assert_eq!(
        (&running["status"], &running["frame"]),
        (&json!("running"), &json!(2))
    );
    let out = root.join("renders/yard");
    std::fs::create_dir_all(&out).expect("out");
    std::fs::write(out.join("yard_000000.png"), b"not really a png").expect("frame");
    std::fs::write(out.join("private.txt"), b"not of this render").expect("other file");
    std::fs::write(
        out.join("yard_render_out.json"),
        json!({ "files": { "frames": ["renders/yard/yard_000000.png"] } }).to_string(),
    )
    .expect("manifest");
    job.finish(RenderOutcome::Done {
        frames: 5,
        files: rendered_files(&root, &out, "renders/yard/yard_render_out.json"),
    });

    let (_, done) = call(&server, "GET", &url, "");
    assert_eq!(done["status"], "done");
    let file = done["files"][0]["url"].as_str().expect("a file URL");
    let auth = format!("Authorization: Bearer {TOKEN}\r\n");
    let (status, head, bytes) = send(&server, "GET", file, &auth, "");
    assert_eq!((status, bytes.as_slice()), (200, b"not really a png".as_slice()));
    assert!(head.contains("Content-Type: image/png"), "{head}");
    for name in ["private.txt", "../yard_render_out.json", "%79ard_000000.png"] {
        let (status, body) = call(&server, "GET", &format!("{url}/files/{name}"), "");
        assert_eq!((status, reason(&body)), (404, "file_not_found"), "{name}");
    }
    #[cfg(unix)]
    {
        // A link put in the file's place does not lead out of the folder.
        std::fs::remove_file(out.join("yard_000000.png")).expect("removed");
        std::os::unix::fs::symlink(
            root.join("assets/levels/yard.level.ron"),
            out.join("yard_000000.png"),
        )
        .expect("link");
        assert_eq!(call(&server, "GET", file, "").0, 404);
    }
}

#[test]
fn a_waiting_render_is_cancelled_and_malformed_requests_name_their_fault() {
    let root = project("render-http-cancel");
    let server = service(&root, |_| {});
    let (_, queued) = call(&server, "POST", "/v1/renders", &request().to_string());
    let url = queued["url"].as_str().expect("url");
    let (status, cancelled) = call(&server, "DELETE", url, "");
    assert_eq!((status, &cancelled["status"]), (200, &json!("cancelled")));
    assert_eq!(call(&server, "GET", "/v1/renders/99", "").0, 404);

    let (status, body) = call(&server, "POST", "/v1/renders", "{");
    assert_eq!((status, reason(&body)), (400, "bad_json"));
    let mut no_scene = request();
    no_scene.as_object_mut().expect("object").remove("scene");
    let (status, body) = call(&server, "POST", "/v1/renders", &no_scene.to_string());
    assert_eq!((status, reason(&body)), (400, "scene_render_invalid"));
}

#[test]
fn a_read_only_project_lists_renders_and_starts_none() {
    let root = project("render-http-read-only");
    let state = root.join(".regia");
    std::fs::create_dir_all(&state).expect("state dir");
    std::fs::write(state.join("agent.toml"), "read_only = true\n").expect("agent.toml");
    let server = service(&root, |_| {});
    assert_eq!(call(&server, "GET", "/v1/renders", "").0, 200);
    let (status, body) = call(&server, "POST", "/v1/renders", &request().to_string());
    assert_eq!((status, reason(&body)), (403, "permission_denied"));
}
