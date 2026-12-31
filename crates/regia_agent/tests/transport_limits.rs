// SPDX-License-Identifier: MPL-2.0
//! The limits of the agent protocol's listeners and the named port (ADR-16022), over the public API:
//! a half-sent request and an idle client are disconnected at their deadlines, a client that stops
//! reading its reply gives its slot back, a client over the connection cap is told why while the
//! connected ones go on, and an app told to use port 0 prints the address it bound.
//!
//! The deadlines under test are short; the limits that must not fire stay at their defaults, and no
//! test asserts how long anything took.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use regia_agent::client::{Client, ClientError};
use regia_agent::endpoint;
use regia_agent::protocol::Response;
use regia_agent::server::{self, Inbound};
use regia_agent::transport::TransportLimits;
use regia_agent::{AgentEndpoint, AgentSettings};
use regia_app::prelude::*;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

/// A deadline that should pass during the test.
const SHORT: Duration = Duration::from_millis(100);

/// How long a test waits for something that must happen before it fails.
const PATIENCE: Duration = Duration::from_secs(30);

/// Opens an authenticated WebSocket whose reads give up after [`PATIENCE`].
fn open(addr: std::net::SocketAddr) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
    let mut request = format!("ws://{addr}").into_client_request()?;
    request.headers_mut().insert(
        "authorization",
        tungstenite::http::HeaderValue::from_static("Bearer secret"),
    );
    let stream = TcpStream::connect(addr).map_err(tungstenite::Error::Io)?;
    stream
        .set_read_timeout(Some(PATIENCE))
        .map_err(tungstenite::Error::Io)?;
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|err| match err {
            tungstenite::HandshakeError::Failure(err) => err,
            tungstenite::HandshakeError::Interrupted(_) => tungstenite::Error::ConnectionClosed,
        })
}

/// The reason in the close frame the server sends, or why none came.
fn close_reason(socket: &mut WebSocket<TcpStream>) -> Result<String, String> {
    match socket.read() {
        Ok(Message::Close(Some(frame))) => Ok(frame.reason.to_string()),
        other => Err(format!("expected a close frame with a reason, got {other:?}")),
    }
}

/// One masked text frame of `text`, as a client sends it (a zero mask leaves the bytes readable).
fn masked_text(text: &str) -> Vec<u8> {
    let len = u8::try_from(text.len()).expect("a short frame");
    assert!(len < 126, "a one-byte length");
    let mut frame = vec![0x81, 0x80 | len, 0, 0, 0, 0];
    frame.extend_from_slice(text.as_bytes());
    frame
}

/// Answers the next request with `result` and returns its method.
fn answer_next(inbox: &crossbeam_channel::Receiver<Inbound>, result: Value) -> String {
    let inbound = inbox.recv_timeout(PATIENCE).expect("a request arrives");
    let id = inbound.request.id.clone().expect("a request id");
    let _ = inbound.reply.send(Response::ok(id, result));
    inbound.request.method
}

const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"app.ping","params":{}}"#;

#[test]
fn half_a_request_is_closed_at_the_read_deadline() {
    let limits = TransportLimits {
        request_read: SHORT,
        ..TransportLimits::default()
    };
    let server = server::start_with_limits("secret".into(), 0, limits).expect("server starts");
    let mut socket = open(server.addr).expect("connects");
    let frame = masked_text(PING);
    socket
        .get_mut()
        .write_all(&frame[..frame.len() / 2])
        .expect("half a request");
    assert_eq!(
        close_reason(&mut socket).as_deref(),
        Ok("request_read_timeout"),
        "the server must close a connection that sends half a request"
    );
    assert!(server.inbox.try_recv().is_err(), "nothing reached the app");
}

/// The half arrives in the same packet as a complete request, so it is already in the server's
/// buffer when the server goes back to reading.
#[test]
fn half_a_request_behind_a_whole_one_is_closed_at_the_read_deadline() {
    let limits = TransportLimits {
        request_read: SHORT,
        ..TransportLimits::default()
    };
    let server = server::start_with_limits("secret".into(), 0, limits).expect("server starts");
    let mut socket = open(server.addr).expect("connects");
    let frame = masked_text(PING);
    let mut bytes = frame.clone();
    bytes.extend_from_slice(&frame[..3]);
    socket
        .get_mut()
        .write_all(&bytes)
        .expect("one and a bit requests");
    assert_eq!(answer_next(&server.inbox, json!({})), "app.ping");
    assert!(
        matches!(socket.read(), Ok(Message::Text(_))),
        "the whole request is answered"
    );
    assert_eq!(close_reason(&mut socket).as_deref(), Ok("request_read_timeout"));
}

#[test]
fn an_idle_connection_is_closed_at_the_idle_limit() {
    let limits = TransportLimits {
        idle: SHORT,
        ..TransportLimits::default()
    };
    let server = server::start_with_limits("secret".into(), 0, limits).expect("server starts");
    let mut socket = open(server.addr).expect("connects");
    assert_eq!(close_reason(&mut socket).as_deref(), Ok("idle_timeout"));
}

/// The app's own time is not idle time: the answer arrives after several idle limits.
#[test]
fn a_slow_answer_is_not_an_idle_connection() {
    let limits = TransportLimits {
        idle: SHORT,
        request_read: SHORT,
        ..TransportLimits::default()
    };
    let server = server::start_with_limits("secret".into(), 0, limits).expect("server starts");
    let mut socket = open(server.addr).expect("connects");
    socket.send(Message::Text(PING.into())).expect("a request");
    let inbound = server.inbox.recv_timeout(PATIENCE).expect("a request arrives");
    // The second receive has nothing to take: it returns after its timeout.
    assert!(server.inbox.recv_timeout(SHORT * 4).is_err());
    let id = inbound.request.id.clone().expect("a request id");
    inbound
        .reply
        .send(Response::ok(id, json!({ "late": true })))
        .expect("the connection still waits");
    match socket.read() {
        Ok(Message::Text(text)) => assert!(text.as_str().contains("late"), "{text}"),
        other => panic!("the answer must arrive, got {other:?}"),
    }
}

/// With one slot, the second client gets in only if the first, which never reads its reply, was
/// disconnected; the first then finds its reply cut short.
#[test]
fn a_client_that_stops_reading_gives_its_slot_back() {
    let limits = TransportLimits {
        reply_write: SHORT,
        max_connections: 1,
        ..TransportLimits::default()
    };
    let server = server::start_with_limits("secret".into(), 0, limits).expect("server starts");
    let mut stuck = open(server.addr).expect("connects");
    stuck.send(Message::Text(PING.into())).expect("a request");
    // Larger than the loopback socket buffers of every platform, so the write has to block.
    const BULK: usize = 96 * 1024 * 1024;
    answer_next(&server.inbox, json!({ "bulk": "x".repeat(BULK) }));
    let inbox = server.inbox.clone();
    let give_up = std::time::Instant::now() + PATIENCE;
    let mut next = loop {
        match open(server.addr) {
            Ok(socket) => break socket,
            Err(err) => assert!(
                std::time::Instant::now() < give_up,
                "the slot of a client that never reads is still taken: {err}"
            ),
        }
    };
    next.send(Message::Text(PING.into())).expect("a request");
    assert_eq!(answer_next(&inbox, json!({})), "app.ping");
    assert!(matches!(next.read(), Ok(Message::Text(_))));
    let (mut taken, mut buf) = (0, vec![0_u8; 1024 * 1024]);
    while taken < BULK {
        match stuck.get_mut().read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => taken += n,
        }
    }
    assert!(
        taken < BULK,
        "the whole reply arrived: the write was never cut off"
    );
}

#[test]
fn the_client_over_the_cap_is_told_why_and_the_others_go_on() {
    let limits = TransportLimits {
        max_connections: 2,
        ..TransportLimits::default()
    };
    let server = server::start_with_limits("secret".into(), 0, limits).expect("server starts");
    let url = format!("ws://{}", server.addr);
    let mut held = [
        Client::connect(&url, "secret").expect("first client"),
        Client::connect(&url, "secret").expect("second client"),
    ];
    // On the wire: an HTTP answer, not a dropped socket.
    match open(server.addr) {
        Err(tungstenite::Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), 503);
            let body = response.body().clone().unwrap_or_default();
            let body = String::from_utf8_lossy(&body).into_owned();
            assert!(body.contains("too_many_connections"), "{body:?}");
        }
        Err(other) => panic!("the refusal must be an HTTP answer, got {other:?}"),
        Ok(_) => panic!("a third client must be refused"),
    }
    // In the client's error.
    match Client::connect(&url, "secret") {
        Err(ClientError::Connection(why)) => assert!(why.contains("too_many_connections"), "{why}"),
        Err(other) => panic!("expected a connection error, got {other}"),
        Ok(_) => panic!("a third client must be refused"),
    }
    let inbox = server.inbox.clone();
    let world = std::thread::spawn(move || {
        for _ in 0..2 {
            answer_next(&inbox, json!({ "ok": true }));
        }
    });
    for client in &mut held {
        let answer = client.call("app.ping", json!({})).expect("still served");
        assert_eq!(answer["ok"], true);
    }
    world.join().expect("answering thread");
}

/// The same three limits on the Unix socket and the Windows pipe.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod local {
    use super::*;

    fn start(name: &str, limits: TransportLimits) -> (std::path::PathBuf, regia_agent::local::LocalServer) {
        let dir = regia_test_utils::unique_temp_dir(name);
        let server = regia_agent::local::start_with_limits("secret".into(), &dir, None, limits)
            .expect("binds")
            .expect("a local transport exists on Linux/macOS/Windows");
        (dir, server)
    }

    #[test]
    fn the_local_client_over_the_cap_is_told_why_and_the_other_goes_on() {
        let (dir, server) = start(
            "agent-local-cap",
            TransportLimits {
                max_connections: 1,
                ..TransportLimits::default()
            },
        );
        let mut held = Client::connect_local(&server.address, "secret").expect("connects");
        match Client::connect_local(&server.address, "secret") {
            Err(ClientError::Connection(why)) => assert!(why.contains("too_many_connections"), "{why}"),
            Err(other) => panic!("expected a connection error, got {other}"),
            Ok(_) => panic!("a second client must be refused"),
        }
        let inbox = server.inbox.clone();
        let world = std::thread::spawn(move || answer_next(&inbox, json!({ "ok": true })));
        let answer = held.call("app.ping", json!({})).expect("still served");
        assert_eq!(answer["ok"], true);
        world.join().expect("answering thread");
        drop(held);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_idle_local_connection_is_closed_at_the_idle_limit() {
        let (dir, server) = start(
            "agent-local-idle",
            TransportLimits {
                idle: SHORT,
                max_connections: 1,
                ..TransportLimits::default()
            },
        );
        let mut idle = Client::connect_local(&server.address, "secret").expect("connects");
        // The only slot is free again once the idle client was disconnected.
        let give_up = std::time::Instant::now() + PATIENCE;
        loop {
            match Client::connect_local(&server.address, "secret") {
                Ok(_) => break,
                Err(err) => assert!(
                    std::time::Instant::now() < give_up,
                    "the idle client still holds the slot: {err}"
                ),
            }
        }
        match idle.call("app.ping", json!({ "timeout_ms": 1000 })) {
            Err(ClientError::Connection(_)) => {}
            other => panic!("the idle client must be disconnected, got {other:?}"),
        }
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn half_a_local_request_is_answered_and_closed_at_the_read_deadline() {
        let (dir, server) = start(
            "agent-local-half",
            TransportLimits {
                request_read: SHORT,
                ..TransportLimits::default()
            },
        );
        let mut stream = std::os::unix::net::UnixStream::connect(&server.address).expect("connects");
        stream.set_read_timeout(Some(PATIENCE)).expect("read timeout");
        let hello = br#"{"bearer":"secret"}"#;
        stream
            .write_all(&(hello.len() as u32).to_le_bytes())
            .expect("handshake header");
        stream.write_all(hello).expect("handshake");
        // A header that promises more bytes than follow.
        stream
            .write_all(&(PING.len() as u32).to_le_bytes())
            .expect("request header");
        stream.write_all(&PING.as_bytes()[..10]).expect("half a request");
        let mut seen = Vec::new();
        stream
            .read_to_end(&mut seen)
            .expect("the server closes the connection");
        let seen = String::from_utf8_lossy(&seen).into_owned();
        assert!(seen.contains("request_read_timeout"), "{seen:?}");
        assert!(server.inbox.try_recv().is_err(), "nothing reached the app");
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Set in a child process of this test binary: run an app with the agent plugin.
const CHILD_ENV: &str = "REGIA_TRANSPORT_TEST_CHILD";
/// Printed by the child once its plugins finished.
const FINISHED: &str = "CHILD_FINISHED";
/// The start of the line that names the bound address.
const LISTENING: &str = "regia-agent-listening ";

/// The child: an app with the agent plugin that stays up until its standard input closes.
fn run_child() {
    // libtest leaves `test <name> ... ` without a line end.
    println!();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentSettings { project_dir: None })
        .add_plugins(regia_agent::AgentPlugin);
    app.finish_plugins();
    let started = app.world().contains_resource::<AgentEndpoint>();
    println!("{FINISHED} {started}");
    let _ = std::io::stdin().read(&mut [0_u8; 1]);
}

/// What a child printed up to [`FINISHED`], with the child still running.
struct AppUnderTest {
    child: std::process::Child,
    base: std::path::PathBuf,
    lines: Vec<String>,
    started: bool,
}

impl AppUnderTest {
    fn start(test: &str, env: &[(&str, &str)]) -> Self {
        let base = regia_test_utils::unique_temp_dir("agent-transport-child");
        let home = base.join("home");
        std::fs::create_dir_all(&home).expect("a private home");
        let mut command = Command::new(std::env::current_exe().expect("test binary path"));
        command
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .current_dir(&home)
            .env(CHILD_ENV, "1")
            .env("REGIA_AGENT_DIR", base.join("agent"))
            .env("HOME", &home)
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("APPDATA", home.join("appdata"))
            .env("LOCALAPPDATA", home.join("localappdata"));
        for name in [
            "REGIA_PROJECT_DIR",
            "REGIA_AGENT_PORT",
            "REGIA_AGENT_SOCKET",
            "REGIA_AGENT_TOKEN",
        ] {
            command.env_remove(name);
        }
        let mut child = command
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("child test process");
        let mut lines = Vec::new();
        let mut started = None;
        for line in BufReader::new(child.stdout.take().expect("child stdout")).lines() {
            let line = line.expect("child output is text");
            if let Some(rest) = line.strip_prefix(FINISHED) {
                started = Some(rest.trim() == "true");
                break;
            }
            lines.push(line);
        }
        let started = started.unwrap_or_else(|| panic!("the child ended early: {lines:?}"));
        Self {
            child,
            base,
            lines,
            started,
        }
    }

    /// The JSON of each listening line.
    fn listening(&self) -> Vec<Value> {
        self.lines
            .iter()
            .filter_map(|line| line.strip_prefix(LISTENING))
            .map(|json| serde_json::from_str(json).unwrap_or_else(|err| panic!("{json:?}: {err}")))
            .collect()
    }
}

impl Drop for AppUnderTest {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn port_zero_prints_the_address_the_discovery_file_names() {
    if std::env::var_os(CHILD_ENV).is_some() {
        run_child();
        return;
    }
    let app = AppUnderTest::start(
        "port_zero_prints_the_address_the_discovery_file_names",
        &[("REGIA_AGENT_PORT", "0")],
    );
    let lines = app.listening();
    assert_eq!(lines.len(), 1, "one listening line: {:?}", app.lines);
    let line = &lines[0];
    let dir = app.base.join("agent");
    let (advert, token) = endpoint::read(&dir).expect("the discovery file");
    assert_eq!(line["url"], advert.url.as_str());
    assert_eq!(line["pid"], advert.pid);
    assert_eq!(
        line["endpoint_file"].as_str().map(std::path::Path::new),
        Some(dir.join("endpoint.json").as_path())
    );
    let port = line["port"].as_u64().expect("a port number");
    assert_ne!(port, 0, "the bound port, not the requested one");
    assert_eq!(advert.url, format!("ws://127.0.0.1:{port}"));
    assert!(
        !app.lines.iter().any(|line| line.contains(&token)),
        "no token on stdout"
    );
    let url = line["url"].as_str().expect("a url");
    assert!(
        Client::connect(url, &token).is_ok(),
        "the printed address takes a connection"
    );
}

/// `--agent` and the plugin alone keep their behavior: a random port, the discovery file, the socket
/// in the agent directory, and nothing on stdout. `REGIA_AGENT_SOCKET` names no socket.
#[test]
fn without_a_named_port_nothing_is_printed() {
    if std::env::var_os(CHILD_ENV).is_some() {
        run_child();
        return;
    }
    let app = AppUnderTest::start(
        "without_a_named_port_nothing_is_printed",
        &[("REGIA_AGENT_SOCKET", "elsewhere.sock")],
    );
    assert!(app.started, "the server runs");
    assert!(app.listening().is_empty(), "{:?}", app.lines);
    let dir = app.base.join("agent");
    let (advert, token) = endpoint::read(&dir).expect("the discovery file");
    assert!(Client::connect(&advert.url, &token).is_ok());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let socket = endpoint::read_socket(&dir)
            .expect("the advertisement reads")
            .expect("the socket is advertised");
        assert!(socket.ends_with("agent.sock"), "{socket}");
        assert!(Client::connect_local(&socket, &token).is_ok());
    }
}

/// A named port that is taken is an error, not a reason to listen somewhere else.
#[test]
fn a_named_port_in_use_starts_no_server() {
    if std::env::var_os(CHILD_ENV).is_some() {
        run_child();
        return;
    }
    let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a taken port");
    let port = taken.local_addr().expect("its address").port().to_string();
    let app = AppUnderTest::start(
        "a_named_port_in_use_starts_no_server",
        &[("REGIA_AGENT_PORT", &port)],
    );
    assert!(!app.started, "no server on another port");
    assert!(app.listening().is_empty(), "{:?}", app.lines);
    assert!(endpoint::read(&app.base.join("agent")).is_err());
}
