// SPDX-License-Identifier: MPL-2.0
//! Real-browser half of W09 (`browser-tests` feature): headless Chromium driven over CDP by the
//! native adapter, against the `bridge_probe` development page (a protocol probe with live
//! browser state; not the game runtime, which the browser runtime lanes add).
//!
//! Required environment (missing = the test FAILS, never skips):
//! - `REGIA_HEADLESS_CHROME`: a Chromium/Chrome binary (headless shell is fine);
//! - `REGIA_WEB_AGENT_PROBE_DIST`: wasm-bindgen `--target web` output of `bridge_probe`;
//! - `REGIA_WEB_AGENT_SHIP_DIST`: the same for `ship_probe`;
//! - `REGIA_CHROMEDRIVER`: a ChromeDriver matching that Chrome, for the W3C WebDriver half (the same
//!   transport Firefox and Safari use; the session's `goog:chromeOptions.binary` is the Chrome above);
//! - `REGIA_GECKODRIVER` and `REGIA_FIREFOX`: geckodriver and a Firefox binary (run `-headless`);
//! - macOS only, for the `_in_safari` tests: `REGIA_SAFARIDRIVER` (`/usr/bin/safaridriver`), with
//!   "Allow remote automation" on in Safari's Developer settings (`safaridriver --enable`). Run them
//!   alone with the `safari` filter; the other tests need the variables above.
//!
//! Chrome runs with `--no-sandbox` (a private profile, loopback pages only) as other browser tests
//! on the test hosts do. No sleeps synchronize the test: Chrome's own "DevTools listening" line,
//! the page's own timer (`wait_for_facade`) and fixed game frames do.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use regia_web_bridge::audit::{PackageProfile, audit_package};
use regia_web_bridge::devtools::cdp::{CdpTransport, PageSelector};
use regia_web_bridge::devtools::webdriver::WebDriverTransport;
use regia_web_bridge::devtools::{DevtoolsTransport, WebBridge};
use regia_web_bridge::wire::{BRIDGE_PROTOCOL, ToPage};
use regia_web_bridge::{BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist};
use serde_json::{Value, json};

const PROBE: &str = "bridge_probe";
const SHIP: &str = "ship_probe";
const FACADE_WAIT: Duration = Duration::from_secs(60);

fn required(name: &str) -> PathBuf {
    std::env::var_os(name).map(PathBuf::from).unwrap_or_else(|| {
        panic!("{name} is required by the browser-tests feature (see the file header); refusing to skip")
    })
}

fn unique_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "regia-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Serves the probe page, its glue and module, and a frames page, on a loopback port.
fn serve(dist: PathBuf, other_origin_port: Option<u16>) -> u16 {
    serve_with(dist, other_origin_port, false)
}

/// [`serve`] with the headers a threaded browser game needs: every response carries
/// `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`
/// (plus a same-origin `Cross-Origin-Resource-Policy` for the glue and module), so the page is
/// cross-origin isolated and the loader would pick the threaded artifact (spec 141 § 4).
fn serve_isolated(dist: PathBuf) -> u16 {
    serve_with(dist, None, true)
}

fn serve_with(dist: PathBuf, other_origin_port: Option<u16>, isolated: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = answer(stream, &dist, other_origin_port, isolated);
        }
    });
    port
}

fn answer(mut stream: TcpStream, dist: &Path, other: Option<u16>, isolated: bool) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
        if stream.read(&mut byte)? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let path = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();
    let page = format!(
        "<!doctype html><meta charset=utf-8><title>bridge probe</title><canvas id=c width=64 height=32></canvas>\
         <script type=module>import init from './{PROBE}.js'; await init();</script>"
    );
    let frames = format!(
        "<!doctype html><meta charset=utf-8><title>frames</title>\
         <iframe name=game src='/index.html'></iframe>\
         <iframe name=other src='http://127.0.0.1:{}/index.html'></iframe>",
        other.unwrap_or(1)
    );
    let (status, kind, body) = match path.as_str() {
        "/" | "/index.html" => ("200 OK", "text/html", page.into_bytes()),
        "/frames.html" => ("200 OK", "text/html", frames.into_bytes()),
        p if p == format!("/{PROBE}.js") => (
            "200 OK",
            "text/javascript",
            std::fs::read(dist.join(format!("{PROBE}.js")))?,
        ),
        p if p == format!("/{PROBE}_bg.wasm") => (
            "200 OK",
            "application/wasm",
            std::fs::read(dist.join(format!("{PROBE}_bg.wasm")))?,
        ),
        _ => ("404 Not Found", "text/plain", Vec::new()),
    };
    let isolation = if isolated {
        "Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n"
    } else {
        ""
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{isolation}Connection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}

/// A private headless Chrome; killed and its profile removed on drop.
struct Chrome {
    child: Child,
    profile: PathBuf,
    devtools: String,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

fn launch(url: &str) -> Chrome {
    let chrome = required("REGIA_HEADLESS_CHROME");
    let profile = unique_dir("web-agent-chrome");
    let mut child = Command::new(&chrome)
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--no-default-browser-check",
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
        ])
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("start {}: {e}", chrome.display()));
    let stderr = child.stderr.take().expect("stderr");
    let mut lines = BufReader::new(stderr).lines();
    let mut devtools = None;
    for line in lines.by_ref() {
        let Ok(line) = line else { break };
        if let Some(ws) = line.split("DevTools listening on ").nth(1) {
            // ws://127.0.0.1:PORT/devtools/browser/<id>
            let authority = ws
                .trim()
                .trim_start_matches("ws://")
                .split('/')
                .next()
                .unwrap_or_default()
                .to_string();
            devtools = Some(format!("http://{authority}"));
            break;
        }
    }
    // Keep draining so Chrome never blocks on a full pipe.
    std::thread::spawn(move || lines.for_each(drop));
    let devtools = devtools.expect("Chrome printed no DevTools endpoint");
    Chrome {
        child,
        profile,
        devtools,
    }
}

fn policy(origin: &str, frame: FrameSelector, permissions: &[BridgePermission]) -> BridgePolicy {
    BridgePolicy {
        token: BridgeToken::generate(),
        origins: OriginAllowlist::new([origin]).expect("allowlist"),
        frame,
        permissions: permissions.iter().copied().collect(),
    }
}

fn req(id: Value, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn code(r: &Value) -> Option<&str> {
    r.get("error")?.get("data")?.get("code")?.as_str()
}

fn b64_decode(text: &str) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        _ => 63,
    };
    let clean: Vec<u8> = text.bytes().filter(|&c| c != b'=').collect();
    let mut out = Vec::new();
    for chunk in clean.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= u32::from(value(c)) << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    out
}

fn connected(chrome: &Chrome, url: &str, frame: &FrameSelector) -> CdpTransport {
    let mut transport =
        CdpTransport::connect(&chrome.devtools, &PageSelector::Url(url.into()), frame).expect("cdp connect");
    assert!(
        transport.wait_for_facade(FACADE_WAIT).expect("wait for facade"),
        "the probe never installed window.regiaAgent"
    );
    transport
}

/// The W09 drive, identical over every transport: discovery, real capabilities, fixed steps,
/// `wait_until`, `expect`, a render-target screenshot, synthetic input that is not an activation,
/// a forged token refused by the page, a deadline cancelled in the page, and a trusted devtools
/// click that is one.
///
/// `driver_activates` is true for a driver that marks the page activated by itself (safaridriver
/// sets `navigator.userActivation.hasBeenActive` once an async script stays pending across frames,
/// see ADR-12275). There the page-level "still not activated" check after synthetic input cannot
/// hold, so only the bridge's own `inject_input` result is checked; every other driver runs both.
///
/// `isolated` is true when the page was served by [`serve_isolated`]: the browser must then report
/// the page cross-origin isolated with nothing unavailable, the condition under which a game loads
/// its threaded artifact. Every other step is the same on both pages.
fn drive_probe<T: DevtoolsTransport>(
    bridge: &mut WebBridge<T>,
    origin: &str,
    driver_activates: bool,
    isolated: bool,
) {
    let hello = bridge.route(&req(json!("h"), "agent.hello", json!({})));
    assert_eq!(hello["id"], json!("h"));
    assert_eq!(hello["result"]["platform"], "web", "{hello}");
    assert_eq!(hello["result"]["origin"], json!(origin));
    let methods: Vec<&str> = hello["result"]["methods"]
        .as_array()
        .expect("methods")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        methods.contains(&"web.capabilities") && methods.contains(&"web.lifecycle_status"),
        "{methods:?}"
    );
    assert!(
        !methods.contains(&"web.package_status"),
        "the probe has no package subsystem: {methods:?}"
    );

    // Real browser facts: isolation follows the COOP/COEP headers the page was served with.
    let caps = bridge.route(&req(json!(1), "web.capabilities", json!({})));
    assert_eq!(caps["result"]["cross_origin_isolated"], json!(isolated), "{caps}");
    if isolated {
        assert_eq!(caps["result"]["unavailable"], json!([]), "{caps}");
    } else {
        assert_eq!(caps["result"]["unavailable"][0]["code"], "web_headers_missing");
    }
    assert_eq!(caps["result"]["audio"], "locked", "no activation yet: {caps}");

    // Fixed steps.
    let paused = bridge.route(&req(json!(2), "play.pause", json!({})));
    let f = paused["result"]["frame"].as_u64().expect("frame");
    let stepped = bridge.route(&req(json!(3), "play.step", json!({ "frames": 5 })));
    assert_eq!(stepped["result"]["frame"].as_u64(), Some(f + 5), "{stepped}");

    // wait_until on a running game.
    bridge.route(&req(json!(4), "play.resume", json!({})));
    let target = f + 5 + 30;
    let waited = bridge.route(&req(
        json!(5),
        "play.wait_until",
        json!({ "condition": { "resource": { "name": "Score", "op": ">=", "value": target } }, "timeout_frames": 1200 }),
    ));
    assert_eq!(waited["result"]["satisfied"], json!(true), "{waited}");

    // expect, then a screenshot of a paused game whose pixel encodes the score.
    bridge.route(&req(json!(6), "play.pause", json!({})));
    let expect = bridge.route(&req(
        json!(7),
        "play.expect",
        json!({ "assertions": [{ "name": "past target", "condition": { "resource": { "name": "Score", "op": ">=", "value": target } } }] }),
    ));
    assert_eq!(expect["result"]["pass"], json!(true), "{expect}");
    // A paused score cannot reach this target. Use the endpoint's seven-second allowance for a
    // four-second wait, including WebDriver's shorter script timeout and the cancel reserve.
    let expired = bridge.route_within(
        &req(
            json!("expired"),
            "play.wait_until",
            json!({ "condition": { "resource": { "name": "Score", "op": "==", "value": 999_999_999u64 } }, "timeout_ms": 4000 }),
        ),
        Duration::from_secs(7),
    );
    assert_eq!(expired["result"]["satisfied"], json!(false), "{expired}");
    assert!(
        expired["result"]["waited_ms"].as_f64().expect("waited_ms") >= 4000.0,
        "{expired}"
    );
    assert!(!bridge.is_lost(), "{expired}");
    let score = expect["result"]["results"][0]["detail"]["Score"]
        .as_u64()
        .expect("score");
    let shot = bridge.route(&req(
        json!("s"),
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 8, "height": 4 }),
    ));
    assert_eq!(shot["result"]["capture"], "render_target", "{shot}");
    let png_bytes = b64_decode(shot["result"]["png_base64"].as_str().expect("png"));
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().expect("png header");
    let mut pixels = vec![0; reader.output_buffer_size().expect("size")];
    let info = reader.next_frame(&mut pixels).expect("png frame");
    assert_eq!((info.width, info.height), (8, 4));
    assert_eq!(
        &pixels[..4],
        &[(score % 256) as u8, 64, 128, 255],
        "the readback shows the paused score"
    );

    // Synthetic input is not an activation.
    let input = bridge.route(&req(
        json!(8),
        "play.inject_input",
        json!({ "events": [{ "type": "key", "key": "Space", "pressed": true }] }),
    ));
    assert_eq!(input["result"]["user_activation"], json!(false), "{input}");
    let life = bridge.route(&req(json!(9), "web.lifecycle_status", json!({})));
    if driver_activates {
        assert!(life["result"]["user_activation"].is_boolean(), "{life}");
        eprintln!(
            "page-level activation check skipped: this driver activates the page itself \
             (user_activation = {})",
            life["result"]["user_activation"]
        );
    } else {
        assert_eq!(life["result"]["user_activation"], json!(false), "{life}");
    }

    // A wrong token straight to the page is refused by the facade itself.
    let forged = serde_json::to_string(&ToPage::Call {
        protocol: BRIDGE_PROTOCOL.into(),
        token: Some(BridgeToken::generate().expose().into()),
        seq: 9999,
        origin: origin.to_string(),
        frame: "top".into(),
        request: req(json!(1), "play.resume", json!({})),
        lease_ms: None,
    })
    .expect("encode");
    let answer = bridge
        .transport_mut()
        .evaluate_call(&forged, Duration::from_secs(30))
        .expect("evaluate")
        .expect("answer");
    assert!(answer.contains("\"token_mismatch\""), "{answer}");

    // Deadline: a 10000-frame step answers web_request_cancelled after the 5 s grace.
    let slow = bridge.route(&req(
        json!("slow"),
        "play.step",
        json!({ "frames": 10000, "timeout_ms": 1 }),
    ));
    assert_eq!(
        (slow["id"].clone(), code(&slow)),
        (json!("slow"), Some("web_request_cancelled")),
        "{slow}"
    );
    let after = bridge.route(&req(json!(10), "agent.hello", json!({})));
    assert_eq!(after["id"], json!(10));
    // The cancel stopped the step in the page: 30 more page frames move no game frame, and the
    // wait that ran them out answers the native `satisfied: false` result (ADR-11836).
    let halted_at = after["result"]["game_frame"].as_u64().expect("game_frame");
    let idle = bridge.route(&req(
        json!(12),
        "play.wait_until",
        json!({ "condition": { "resource": { "name": "Score", "op": "==", "value": 999_999_999u64 } }, "timeout_frames": 30 }),
    ));
    assert_eq!(idle["result"]["satisfied"], json!(false), "{idle}");
    assert_eq!(idle["result"]["waited_frames"].as_u64(), Some(30), "{idle}");
    let still = bridge.route(&req(json!(13), "agent.hello", json!({})));
    assert_eq!(
        still["result"]["game_frame"].as_u64(),
        Some(halted_at),
        "a cancelled step kept the paused game running: {still}"
    );

    // A trusted devtools click is a real activation; the page reports it.
    bridge
        .transport_mut()
        .trusted_click(10.0, 10.0)
        .expect("trusted click");
    let life = bridge.route(&req(json!(11), "web.lifecycle_status", json!({})));
    assert_eq!(life["result"]["user_activation"], json!(true), "{life}");
}

#[test]
fn web_agent_wait_expect_capture_in_chrome() {
    let port = serve(required("REGIA_WEB_AGENT_PROBE_DIST"), None);
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/index.html");
    let chrome = launch(&url);
    let transport = connected(&chrome, &url, &FrameSelector::Top);
    let mut bridge = WebBridge::attach(
        policy(
            &origin,
            FrameSelector::Top,
            &[BridgePermission::Read, BridgePermission::Play],
        ),
        transport,
    )
    .expect("attach");

    drive_probe(&mut bridge, &origin, false, false);
}

/// Evaluates `expression` in the page over a devtools connection of its own, awaits its promise and returns
/// the string it resolves to.
fn evaluate(chrome: &Chrome, page_url: &str, expression: &str) -> String {
    let targets = regia_web_bridge::devtools::http::request(
        "GET",
        &format!("{}/json/list", chrome.devtools),
        None,
        Duration::from_secs(30),
    )
    .expect("target list");
    let targets: Vec<Value> = serde_json::from_str(&targets.body).expect("target list JSON");
    let ws = targets
        .iter()
        .find(|t| t["url"] == json!(page_url))
        .and_then(|t| t["webSocketDebuggerUrl"].as_str())
        .expect("page target");
    let stream = TcpStream::connect(
        ws.trim_start_matches("ws://")
            .split('/')
            .next()
            .unwrap_or_default(),
    )
    .expect("devtools connection");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("read timeout");
    let (mut socket, _) = tungstenite::client(ws, stream).expect("devtools websocket");
    let call = json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": { "expression": expression, "awaitPromise": true, "returnByValue": true },
    });
    socket
        .send(tungstenite::Message::text(call.to_string()))
        .expect("send");
    loop {
        let message = socket.read().expect("evaluation answer");
        let Ok(text) = message.to_text() else { continue };
        let answer: Value = serde_json::from_str(text).unwrap_or_default();
        if answer["id"] == json!(1) {
            return answer["result"]["result"]["value"]
                .as_str()
                .unwrap_or_else(|| panic!("{answer}"))
                .to_string();
        }
    }
}

/// `timeout_frames: N` waits N page frames after the one that took the call: that one ran before the call
/// arrived. `agent.hello` queued in the same page task reads the game frame the call was taken on.
#[test]
fn web_agent_wait_counts_frames_after_the_call_in_chrome() {
    let port = serve(required("REGIA_WEB_AGENT_PROBE_DIST"), None);
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/index.html");
    let chrome = launch(&url);
    let policy = policy(&origin, FrameSelector::Top, &[BridgePermission::Read]);
    let token = policy.token.expose().to_string();
    let _bridge = WebBridge::attach(policy, connected(&chrome, &url, &FrameSelector::Top)).expect("attach");
    let call = |seq: u64, method: &str, params: Value| {
        serde_json::to_string(&ToPage::Call {
            protocol: BRIDGE_PROTOCOL.into(),
            token: Some(token.clone()),
            seq,
            origin: origin.clone(),
            frame: "top".into(),
            request: req(json!(seq), method, params),
            lease_ms: None,
        })
        .expect("encode")
    };
    for (seq, frames) in [(1000, 1), (2000, 3)] {
        let hello = call(seq, "agent.hello", json!({}));
        let never = json!({ "resource": { "name": "Score", "op": "==", "value": 999_999_999u64 } });
        let wait = call(
            seq + 1,
            "play.wait_until",
            json!({ "condition": never, "timeout_frames": frames }),
        );
        let answers = evaluate(
            &chrome,
            &url,
            &format!(
                "Promise.all([regiaAgent.call({}), regiaAgent.call({})]).then((a) => '[' + a.join(',') + ']')",
                json!(hello),
                json!(wait)
            ),
        );
        let answers: Value = serde_json::from_str(&answers).expect("answers");
        let taken = answers[0]["response"]["result"]["game_frame"]
            .as_u64()
            .unwrap_or_else(|| panic!("{answers}"));
        let done = &answers[1]["response"]["result"];
        assert_eq!(done["satisfied"], json!(false), "{answers}");
        assert_eq!(done["waited_frames"].as_u64(), Some(frames), "{answers}");
        assert_eq!(done["frame"].as_u64(), Some(taken + frames), "{answers}");
    }
}

#[test]
fn web_agent_wait_expect_capture_isolated_in_chrome() {
    let port = serve_isolated(required("REGIA_WEB_AGENT_PROBE_DIST"));
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/index.html");
    let chrome = launch(&url);
    let transport = connected(&chrome, &url, &FrameSelector::Top);
    let mut bridge = WebBridge::attach(
        policy(
            &origin,
            FrameSelector::Top,
            &[BridgePermission::Read, BridgePermission::Play],
        ),
        transport,
    )
    .expect("attach");

    drive_probe(&mut bridge, &origin, false, true);
}

#[test]
fn web_agent_denies_wrong_origin_frame_in_chrome() {
    let dist = required("REGIA_WEB_AGENT_PROBE_DIST");
    let other_port = serve(dist.clone(), None);
    let port = serve(dist, Some(other_port));
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/frames.html");
    let chrome = launch(&url);

    // The facade in "game" answers as frame "name:game": a policy for the top frame is refused,
    // and the refused attach binds nothing (the right one below still succeeds on this page).
    let game = FrameSelector::Name { name: "game".into() };
    let err = WebBridge::attach(
        policy(&origin, FrameSelector::Top, &[BridgePermission::Read]),
        connected(&chrome, &url, &game),
    )
    .expect_err("frame mismatch");
    assert_eq!(err.reason(), Some("frame_mismatch"), "{err:?}");

    // The same-origin frame named "game" can be driven when it is the selected frame.
    let mut bridge = WebBridge::attach(
        policy(&origin, game.clone(), &[BridgePermission::Read]),
        connected(&chrome, &url, &game),
    )
    .expect("attach the game frame");
    let hello = bridge.route(&req(json!(1), "agent.hello", json!({})));
    assert_eq!(hello["result"]["frame"], "name:game", "{hello}");
    // Read-only bridge: play is refused before it leaves.
    let r = bridge.route(&req(json!(2), "play.pause", json!({})));
    assert_eq!(r["error"]["data"]["reason"], "permission", "{r}");
    drop(bridge);

    // A second run cannot take the bound page over without a reload.
    let err = WebBridge::attach(
        policy(&origin, game.clone(), &[BridgePermission::Read]),
        connected(&chrome, &url, &game),
    )
    .expect_err("already bound");
    assert_eq!(err.reason(), Some("token_already_set"), "{err:?}");

    // The cross-origin frame "other" is not on the allowlist.
    let other = FrameSelector::Name { name: "other".into() };
    let err = WebBridge::attach(
        policy(&origin, other.clone(), &[BridgePermission::Read]),
        connected(&chrome, &url, &other),
    )
    .expect_err("other origin");
    assert_eq!(err.reason(), Some("origin_not_allowed"), "{err:?}");

    // The top frame has no facade at all.
    let mut top = CdpTransport::connect(
        &chrome.devtools,
        &PageSelector::Url(url.clone()),
        &FrameSelector::Top,
    )
    .expect("top");
    assert!(
        !top.wait_for_facade(Duration::from_millis(500)).expect("wait"),
        "frames.html loads no wasm"
    );
}

#[test]
fn web_agent_shipping_has_no_bridge_on_built_modules() {
    let read =
        |dist: &Path, name: &str| std::fs::read(dist.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let ship = required("REGIA_WEB_AGENT_SHIP_DIST");
    let (wasm, js) = (
        read(&ship, &format!("{SHIP}_bg.wasm")),
        read(&ship, &format!("{SHIP}.js")),
    );
    let findings = audit_package(
        PackageProfile::Shipping,
        [
            ("ship_probe_bg.wasm", wasm.as_slice()),
            ("ship_probe.js", js.as_slice()),
        ],
    );
    assert!(
        findings.is_empty(),
        "the shipping-profile module carries bridge parts: {findings:?}"
    );

    let dev = required("REGIA_WEB_AGENT_PROBE_DIST");
    let (wasm, js) = (
        read(&dev, &format!("{PROBE}_bg.wasm")),
        read(&dev, &format!("{PROBE}.js")),
    );
    let findings = audit_package(
        PackageProfile::Shipping,
        [
            ("bridge_probe_bg.wasm", wasm.as_slice()),
            ("bridge_probe.js", js.as_slice()),
        ],
    );
    let whats: Vec<String> = findings
        .iter()
        .map(|f| format!("{}:{}", f.file, f.what))
        .collect();
    assert!(
        whats
            .iter()
            .any(|w| w == "bridge_probe_bg.wasm:export:regia_web_bridge_installed"),
        "{whats:?}"
    );
    assert!(
        whats
            .iter()
            .any(|w| w == "bridge_probe_bg.wasm:marker:regiaAgent"),
        "{whats:?}"
    );
    assert!(
        whats.iter().any(|w| w.starts_with("bridge_probe.js:marker:")),
        "the glue names the export: {whats:?}"
    );
    assert!(
        audit_package(
            PackageProfile::Development,
            [("bridge_probe_bg.wasm", wasm.as_slice())]
        )
        .is_empty()
    );
}

/// A WebDriver browser under test.
#[derive(Clone, Copy, Debug)]
enum Browser {
    /// ChromeDriver driving `REGIA_HEADLESS_CHROME`.
    Chrome,
    /// geckodriver driving `REGIA_FIREFOX` headless.
    Firefox,
    /// safaridriver driving Safari (macOS; not headless; needs "Allow remote automation").
    #[cfg(target_os = "macos")]
    Safari,
}

impl Browser {
    /// Whether the driver marks the page activated by itself while an agent call waits across
    /// frames, so a page-level "no activation" check cannot hold (ADR-12275).
    fn activates_page(self) -> bool {
        match self {
            Browser::Chrome | Browser::Firefox => false,
            #[cfg(target_os = "macos")]
            Browser::Safari => true,
        }
    }
}

/// A private WebDriver server on a loopback port; killed on drop.
struct Driver {
    child: Child,
    base: String,
    browser: Browser,
}

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn launch_driver(browser: Browser) -> Driver {
    let (env, ready) = match browser {
        Browser::Chrome => ("REGIA_CHROMEDRIVER", Some("started successfully")),
        Browser::Firefox => ("REGIA_GECKODRIVER", Some("Listening on")),
        #[cfg(target_os = "macos")]
        Browser::Safari => ("REGIA_SAFARIDRIVER", None),
    };
    let driver = required(env);
    // A free loopback port: both drivers take an explicit one.
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    let mut command = Command::new(&driver);
    match browser {
        Browser::Chrome => command
            .arg(format!("--port={port}"))
            .arg("--allowed-ips=127.0.0.1"),
        Browser::Firefox => command.args(["--host", "127.0.0.1", "--port", &port.to_string()]),
        #[cfg(target_os = "macos")]
        Browser::Safari => command.args(["--port", &port.to_string()]),
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("start {}: {e}", driver.display()));
    // Its own ready line (on stdout or stderr, by driver) says it listens; both pipes keep
    // draining so the driver never blocks on a full one.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let out = child.stdout.take().expect("stdout");
    let err = child.stderr.take().expect("stderr");
    let tx2 = tx.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx2.send(line);
        }
    });
    match ready {
        Some(ready) => {
            let started = rx.iter().any(|line| line.contains(ready));
            assert!(started, "{env} did not start");
        }
        None => wait_listening(port, &mut child, env),
    }
    Driver {
        child,
        base: format!("http://127.0.0.1:{port}"),
        browser,
    }
}

/// For a driver that prints no ready line (safaridriver): its port accepting a connection says it
/// listens. Bounded attempts; the short pause only paces the probe, nothing is timed.
fn wait_listening(port: u16, child: &mut Child, env: &str) {
    for _ in 0..600 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("{env} exited before listening: {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{env} never listened on 127.0.0.1:{port}");
}

fn webdriver_session(driver: &Driver, url: &str, frame: &FrameSelector) -> WebDriverTransport {
    let caps = match driver.browser {
        Browser::Chrome => json!({
            "browserName": "chrome",
            "goog:chromeOptions": {
                "binary": required("REGIA_HEADLESS_CHROME").to_string_lossy(),
                "args": ["--headless", "--no-sandbox", "--disable-dev-shm-usage", "--no-first-run"]
            }
        }),
        Browser::Firefox => json!({
            "browserName": "firefox",
            "moz:firefoxOptions": {
                "binary": required("REGIA_FIREFOX").to_string_lossy(),
                "args": ["-headless"]
            }
        }),
        #[cfg(target_os = "macos")]
        Browser::Safari => json!({ "browserName": "safari" }),
    };
    let mut transport = WebDriverTransport::new_session_with_capabilities(&driver.base, &caps, url, frame)
        .expect("webdriver session");
    assert!(
        transport.wait_for_facade(FACADE_WAIT).expect("wait for facade"),
        "the probe never installed window.regiaAgent"
    );
    transport
}

fn webdriver_drive(browser: Browser) {
    webdriver_drive_on(browser, false);
}

fn webdriver_drive_on(browser: Browser, isolated: bool) {
    let dist = required("REGIA_WEB_AGENT_PROBE_DIST");
    let port = if isolated {
        serve_isolated(dist)
    } else {
        serve(dist, None)
    };
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/index.html");
    let driver = launch_driver(browser);
    let transport = webdriver_session(&driver, &url, &FrameSelector::Top);
    let mut bridge = WebBridge::attach(
        policy(
            &origin,
            FrameSelector::Top,
            &[BridgePermission::Read, BridgePermission::Play],
        ),
        transport,
    )
    .expect("attach");
    assert_eq!(bridge.transport_mut().kind(), "webdriver");
    drive_probe(&mut bridge, &origin, browser.activates_page(), isolated);
}

fn webdriver_denies(browser: Browser) {
    let dist = required("REGIA_WEB_AGENT_PROBE_DIST");
    let other_port = serve(dist.clone(), None);
    let port = serve(dist, Some(other_port));
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/frames.html");
    let driver = launch_driver(browser);

    // An authorize aimed at the top frame reaches the "game" facade and is refused there, binding
    // nothing: the right run then attaches on the same page and session.
    let game = FrameSelector::Name { name: "game".into() };
    let mut transport = webdriver_session(&driver, &url, &game);
    let stray = serde_json::to_string(&ToPage::Authorize {
        protocol: BRIDGE_PROTOCOL.into(),
        token: BridgeToken::generate().expose().into(),
        origin: origin.clone(),
        frame: "top".into(),
    })
    .expect("encode");
    let answer = transport
        .evaluate_call(&stray, Duration::from_secs(30))
        .expect("evaluate")
        .expect("answer");
    assert!(answer.contains("\"frame_mismatch\""), "{answer}");
    let mut bridge = WebBridge::attach(policy(&origin, game, &[BridgePermission::Read]), transport)
        .expect("attach the game frame after the refused one");
    let hello = bridge.route(&req(json!(1), "agent.hello", json!({})));
    assert_eq!(hello["result"]["frame"], "name:game", "{hello}");
    let r = bridge.route(&req(json!(2), "play.pause", json!({})));
    assert_eq!(r["error"]["data"]["reason"], "permission", "{r}");
    drop(bridge);

    // The cross-origin frame "other" is found by its element name and refused by the allowlist.
    let other = FrameSelector::Name { name: "other".into() };
    let transport = webdriver_session(&driver, &url, &other);
    let err = WebBridge::attach(policy(&origin, other, &[BridgePermission::Read]), transport)
        .expect_err("other origin");
    assert_eq!(err.reason(), Some("origin_not_allowed"), "{err:?}");
}

#[test]
fn web_agent_wait_expect_capture_over_chromedriver() {
    webdriver_drive(Browser::Chrome);
}

#[test]
fn web_agent_wait_expect_capture_isolated_over_chromedriver() {
    webdriver_drive_on(Browser::Chrome, true);
}

#[test]
fn web_agent_denies_wrong_origin_frame_over_chromedriver() {
    webdriver_denies(Browser::Chrome);
}

#[test]
fn web_agent_wait_expect_capture_in_firefox() {
    webdriver_drive(Browser::Firefox);
}

#[test]
fn web_agent_denies_wrong_origin_frame_in_firefox() {
    webdriver_denies(Browser::Firefox);
}

#[cfg(target_os = "macos")]
#[test]
fn web_agent_wait_expect_capture_in_safari() {
    webdriver_drive(Browser::Safari);
}

#[cfg(target_os = "macos")]
#[test]
fn web_agent_denies_wrong_origin_frame_in_safari() {
    webdriver_denies(Browser::Safari);
}
