// SPDX-License-Identifier: MPL-2.0
//! The WebDriver transport against a loopback stand-in WebDriver server that hosts the real facade
//! and fixture: session, navigation, frame selection by name, script timeouts, Execute Async Script,
//! cancellation after a script timeout, pointer actions and session deletion, over real HTTP.
//! It proves the transport's wire behavior, not a browser: Firefox (geckodriver) and Safari
//! (safaridriver) runs are owed (ADR-11328).

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use common::{Fixture, ORIGIN, PAGE, code, policy, req};
use regia_web_bridge::devtools::in_process::SteppedHost;
use regia_web_bridge::devtools::webdriver::WebDriverTransport;
use regia_web_bridge::devtools::{DevtoolsTransport, WebBridge};
use regia_web_bridge::facade::{Answer, Facade};
use regia_web_bridge::wire::FromPage;
use regia_web_bridge::{BridgePermission, BridgeToken, FrameSelector};
use serde_json::{Value, json};

#[derive(Default)]
struct Driver {
    log: Vec<String>,
    url: String,
    frame: Option<u64>,
    script_ms: u64,
    sessions: u32,
    caps: Value,
    deleted: u32,
    actions: u32,
    /// The error name an expired script timeout answers: W3C `script timeout` when `None`;
    /// safaridriver answers `timeout`.
    timeout_error: Option<&'static str>,
    /// The expired script's error `message` repeats the frame it was given, as a driver reports a
    /// page script that threw or `alert`ed its argument.
    message_echoes_frame: bool,
    facade: Facade,
    host: Fixture,
}

impl Driver {
    fn route(&mut self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        self.log.push(format!("{method} {path}"));
        let rest = path.strip_prefix("/session").unwrap_or(path);
        match (method, rest) {
            ("POST", "") => {
                self.sessions += 1;
                self.caps = body["capabilities"]["alwaysMatch"].clone();
                (200, json!({ "value": { "sessionId": "s1", "capabilities": {} } }))
            }
            ("DELETE", "/s1") => {
                self.deleted += 1;
                (200, json!({ "value": null }))
            }
            ("POST", "/s1/url") => {
                self.url = body["url"].as_str().unwrap_or_default().to_string();
                (200, json!({ "value": null }))
            }
            ("POST", "/s1/frame") => {
                self.frame = body["id"].as_u64();
                (200, json!({ "value": null }))
            }
            ("POST", "/s1/timeouts") => {
                self.script_ms = body["script"].as_u64().unwrap_or(30_000);
                (200, json!({ "value": null }))
            }
            ("POST", "/s1/execute/sync") => {
                let script = body["script"].as_str().unwrap_or_default();
                if script.contains("window.frames") {
                    (200, json!({ "value": ["ads", "game"] }))
                } else if script.contains("location.href") {
                    let url = if self.frame.is_some() {
                        format!("{ORIGIN}/game.html")
                    } else {
                        self.url.clone()
                    };
                    (200, json!({ "value": url }))
                } else {
                    (
                        500,
                        json!({ "value": { "error": "javascript error", "message": "unexpected script" } }),
                    )
                }
            }
            ("POST", "/s1/execute/async") if body["args"][0].is_u64() => {
                // The facade wait: this page's facade is installed from the start.
                (200, json!({ "value": true }))
            }
            ("POST", "/s1/execute/async") => {
                let frame = body["args"][0].as_str().unwrap_or_default().to_string();
                let seq = match self.facade.handle(&mut self.host, &frame) {
                    Answer::Now(answer) => {
                        self.facade.take_completed();
                        return (
                            200,
                            json!({ "value": serde_json::to_string(&answer).unwrap_or_default() }),
                        );
                    }
                    Answer::Later(seq) => seq,
                };
                // The script timeout in 60 Hz page frames.
                let budget = self.script_ms.div_ceil(16);
                for i in 0..=budget {
                    if let Some(reply) = self.facade.take_completed().into_iter().find(|r| r.seq == seq) {
                        let text = serde_json::to_string(&FromPage::Reply(reply)).unwrap_or_default();
                        return (200, json!({ "value": text }));
                    }
                    self.host.run_frame();
                    self.facade.tick(&mut self.host, i as f64 * 16.0);
                }
                let error = self.timeout_error.unwrap_or("script timeout");
                let message = if self.message_echoes_frame {
                    format!("Error: {frame}")
                } else {
                    "the script did not finish".into()
                };
                (500, json!({ "value": { "error": error, "message": message } }))
            }
            ("POST", "/s1/actions") => {
                self.actions += 1;
                (200, json!({ "value": null }))
            }
            ("DELETE", "/s1/actions") => (200, json!({ "value": null })),
            _ => (
                404,
                json!({ "value": { "error": "unknown command", "message": path } }),
            ),
        }
    }
}

fn serve(driver: Arc<Mutex<Driver>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = answer(stream, &driver);
        }
    });
    base
}

fn answer(mut stream: TcpStream, driver: &Mutex<Driver>) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let (head_end, length) = loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_string();
            let length = head
                .lines()
                .find_map(|l| {
                    l.split_once(':')
                        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                })
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (at + 4, length);
        }
    };
    while raw.len() < head_end + length {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut words = head.split_whitespace();
    let (method, path) = (
        words.next().unwrap_or_default().to_string(),
        words.next().unwrap_or_default().to_string(),
    );
    let body: Value = serde_json::from_slice(&raw[head_end..]).unwrap_or(Value::Null);
    let (status, value) = match driver.lock() {
        Ok(mut d) => d.route(&method, &path, &body),
        Err(_) => (500, Value::Null),
    };
    let text = value.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
        text.len()
    )
}

#[test]
fn webdriver_transport_drives_the_facade_over_http() {
    let driver = Arc::new(Mutex::new(Driver {
        host: Fixture::new(),
        ..Driver::default()
    }));
    let base = serve(driver.clone());
    let token = BridgeToken::generate();
    {
        let mut transport =
            WebDriverTransport::new_session(&base, "firefox", PAGE, &FrameSelector::Top).expect("session");
        assert_eq!(
            driver.lock().expect("lock").caps,
            json!({ "browserName": "firefox" })
        );
        assert!(
            transport
                .wait_for_facade(std::time::Duration::from_secs(5))
                .expect("wait")
        );
        let mut bridge = WebBridge::attach(
            policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
            transport,
        )
        .expect("attach");
        let hello = bridge.route(&req(json!("h"), "agent.hello", json!({})));
        assert_eq!(hello["id"], json!("h"));
        assert_eq!(hello["result"]["platform"], "web", "{hello}");

        bridge.route(&req(json!(1), "play.pause", json!({})));
        let stepped = bridge.route(&req(json!(2), "play.step", json!({ "frames": 7 })));
        assert_eq!(stepped["result"]["frame"], json!(7), "{stepped}");

        // A script timeout is the transport's "no answer in time": the adapter cancels in the page.
        let slow = bridge.route(&req(
            json!("slow"),
            "play.step",
            json!({ "frames": 1000, "timeout_ms": 1 }),
        ));
        assert_eq!(code(&slow), Some("web_request_cancelled"), "{slow}");
        assert!(
            driver.lock().expect("lock").facade.pending().is_empty(),
            "the page dropped the call"
        );

        bridge.transport_mut().trusted_click(5.0, 5.0).expect("actions");
    }
    let d = driver.lock().expect("lock");
    assert_eq!((d.sessions, d.deleted, d.actions), (1, 1, 1), "{:?}", d.log);
    assert_eq!(d.url, PAGE);
    assert!(d.log.iter().any(|l| l == "POST /session/s1/timeouts"));
}

#[test]
fn webdriver_frames_are_selected_by_name_and_checked() {
    let driver = Arc::new(Mutex::new(Driver {
        host: Fixture::new(),
        ..Driver::default()
    }));
    let base = serve(driver.clone());
    let game = FrameSelector::Name { name: "game".into() };
    let transport = WebDriverTransport::new_session(&base, "safari", PAGE, &game).expect("session");
    assert_eq!(
        driver.lock().expect("lock").frame,
        Some(1),
        "\"game\" is the second frame"
    );
    // The fixture's facade answers as frame "top", so a policy for "name:game" is refused.
    let token = BridgeToken::generate();
    let mut p = policy(&token, &[BridgePermission::Read]);
    p.frame = game.clone();
    let err = WebBridge::attach(p, transport).expect_err("frame mismatch");
    assert_eq!(err.reason(), Some("frame_mismatch"), "{err:?}");

    // No frame of that name: refused before any call.
    let err = WebDriverTransport::new_session(
        &base,
        "safari",
        PAGE,
        &FrameSelector::Name { name: "nope".into() },
    )
    .expect_err("missing frame");
    assert_eq!(err.reason(), Some("target_not_found"));
    // Devtools frame ids are a CDP notion.
    let err = WebDriverTransport::new_session(&base, "safari", PAGE, &FrameSelector::Id { id: "F1".into() })
        .expect_err("id");
    assert_eq!(err.regia_code(), Some("F0002"));
    let mut t = WebDriverTransport::attach(&base, "s1", &FrameSelector::Top).expect("attach existing");
    assert_eq!(t.frame_url(std::time::Duration::from_secs(5)).expect("url"), PAGE);
}

#[test]
fn webdriver_sessions_take_vendor_capabilities() {
    let driver = Arc::new(Mutex::new(Driver {
        host: Fixture::new(),
        ..Driver::default()
    }));
    let base = serve(driver.clone());
    let caps = json!({
        "browserName": "chrome",
        "goog:chromeOptions": { "binary": "/opt/chrome-headless-shell", "args": ["--headless"] }
    });
    let transport =
        WebDriverTransport::new_session_with_capabilities(&base, &caps, PAGE, &FrameSelector::Top)
            .expect("session");
    assert_eq!(
        driver.lock().expect("lock").caps,
        caps,
        "alwaysMatch is sent unchanged"
    );
    drop(transport);
    assert_eq!(
        driver.lock().expect("lock").deleted,
        1,
        "an owned session is deleted on drop"
    );

    let err = WebDriverTransport::new_session_with_capabilities(
        &base,
        &json!(["chrome"]),
        PAGE,
        &FrameSelector::Top,
    )
    .expect_err("not an object");
    assert_eq!(err.regia_code(), Some("F0002"), "{err:?}");
    assert_eq!(
        driver.lock().expect("lock").sessions,
        1,
        "refused before any session"
    );
}

#[test]
fn webdriver_safari_timeout_name_also_cancels() {
    // safaridriver names an expired Execute Async Script timeout `timeout`, not `script timeout`.
    let driver = Arc::new(Mutex::new(Driver {
        host: Fixture::new(),
        timeout_error: Some("timeout"),
        ..Driver::default()
    }));
    let base = serve(driver.clone());
    let token = BridgeToken::generate();
    let transport =
        WebDriverTransport::new_session(&base, "safari", PAGE, &FrameSelector::Top).expect("session");
    let mut bridge = WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        transport,
    )
    .expect("attach");
    bridge.route(&req(json!(1), "play.pause", json!({})));
    let slow = bridge.route(&req(
        json!("slow"),
        "play.step",
        json!({ "frames": 1000, "timeout_ms": 1 }),
    ));
    assert_eq!(code(&slow), Some("web_request_cancelled"), "{slow}");
    assert!(
        driver.lock().expect("lock").facade.pending().is_empty(),
        "the page dropped the call"
    );
    let after = bridge.route(&req(json!(2), "agent.hello", json!({})));
    assert_eq!(after["id"], json!(2), "{after}");
}

#[test]
fn webdriver_other_errors_stay_devtools_failures() {
    // Only the timeout names mean "no answer in time"; any other driver error is reported as is.
    let driver = Arc::new(Mutex::new(Driver {
        host: Fixture::new(),
        timeout_error: Some("javascript error"),
        ..Driver::default()
    }));
    let base = serve(driver.clone());
    let token = BridgeToken::generate();
    let transport =
        WebDriverTransport::new_session(&base, "safari", PAGE, &FrameSelector::Top).expect("session");
    let mut bridge = WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        transport,
    )
    .expect("attach");
    bridge.route(&req(json!(1), "play.pause", json!({})));
    let slow = bridge.route(&req(
        json!("slow"),
        "play.step",
        json!({ "frames": 1000, "timeout_ms": 1 }),
    ));
    assert_eq!(code(&slow), Some("web_devtools_failed"), "{slow}");
    assert_eq!(
        slow["error"]["data"]["webdriver_error"],
        json!("javascript error"),
        "{slow}"
    );
}

#[test]
fn webdriver_failed_call_is_dropped_in_the_page_without_page_text() {
    // The page accepted the step, then the driver failed the evaluation with a script error whose
    // message is page text (here the bridge frame itself). The adapter answers a fixed message and
    // tells the page to drop the call, so the paused game stops stepping.
    let driver = Arc::new(Mutex::new(Driver {
        host: Fixture::new(),
        timeout_error: Some("javascript error"),
        message_echoes_frame: true,
        ..Driver::default()
    }));
    let base = serve(driver.clone());
    let token = BridgeToken::generate();
    let transport =
        WebDriverTransport::new_session(&base, "safari", PAGE, &FrameSelector::Top).expect("session");
    let mut bridge = WebBridge::attach(
        policy(&token, &[BridgePermission::Read, BridgePermission::Play]),
        transport,
    )
    .expect("attach");
    bridge.route(&req(json!(1), "play.pause", json!({})));
    let failed = bridge.route(&req(
        json!("slow"),
        "play.step",
        json!({ "frames": 1000, "timeout_ms": 1 }),
    ));
    assert_eq!(code(&failed), Some("web_devtools_failed"), "{failed}");
    assert_eq!(
        failed["error"]["data"]["webdriver_error"],
        json!("javascript error"),
        "{failed}"
    );
    let text = failed.to_string();
    for page_text in ["regia-web-bridge/1", "\\\"kind\\\"", "play.step", "Error: "] {
        assert!(
            !text.contains(page_text),
            "the driver's message (page text `{page_text}`) reached the answer: {text}"
        );
    }
    let d = driver.lock().expect("lock");
    assert!(
        d.facade.pending().is_empty(),
        "the page still holds the failed step: {:?}",
        d.facade.pending()
    );
    assert_eq!(d.host.steps_left, 0, "the paused game still has steps to run");
}
