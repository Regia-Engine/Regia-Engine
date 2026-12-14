// SPDX-License-Identifier: MPL-2.0
//! Real headless-Chrome run of the `browser_audio_input` probe (ADR-11330, plan W05 browser half).
//!
//! Build the probe first (wasm32 example + matching wasm-bindgen 0.2.129),
//! then set `REGIA_WEB_AUDIO_INPUT_DIST` and `REGIA_HEADLESS_CHROME`. With
//! `REGIA_WEB_GAMES_REQUIRE_BROWSER=1` a missing artifact or browser fails instead of skipping.
//! The browser keeps its default autoplay policy (no override flag). Every gesture in the probe is
//! synthetic: this proves refusals, bounds, DOM routing and Gamepad API mapping in a real browser,
//! not trusted activation or audible output.
//!
//! The second test adds the trusted phase: Chrome runs with
//! `--autoplay-policy=document-user-activation-required` (Chrome's default, named explicitly; a
//! context cannot start before the document has user activation; `user-gesture-required` let a
//! headless top-level page start its context unlocked) and this driver clicks the page's enable-sound
//! button through the DevTools protocol (`Input.dispatchMouseEvent`), which the browser delivers as
//! a trusted event with user activation, the same path a real mouse takes from the input pipeline.
//! The page captures the mixer's actual output through an analyser tap (no microphone, no shared
//! memory). It is still a headless browser on a server: audible output on real speakers remains a
//! headed Mac/Windows check.

#![cfg(not(target_arch = "wasm32"))]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[path = "../../../tools/web_browser_driver.rs"]
mod browser;

#[test]
fn real_browser_refuses_synthetic_unlock_routes_keys_and_maps_gamepads() {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var_os("REGIA_WEB_AUDIO_INPUT_DIST").map(PathBuf::from);
    let chrome = std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(
            !required,
            "set REGIA_WEB_AUDIO_INPUT_DIST and REGIA_HEADLESS_CHROME"
        );
        eprintln!("browser audio/input probe not run: dist/browser not configured");
        return;
    };
    let profile = regia_test_utils::TempDir::new("web-audio-input-chrome");
    let result = browser::run(
        &chrome,
        dist,
        "browser_audio_input",
        include_bytes!("browser_audio_input.html"),
        "",
        &["--disable-gpu"],
        profile.path(),
    );
    let result = result.unwrap_or_else(|error| format!("driver_failed:{error}"));
    eprintln!("browser_audio_input: {result}");
    assert!(result.starts_with("ok:"), "{result}");
    for expected in [
        "audio_after=",
        "synthetic_refusals=3",
        "held=8",
        "discarded=12",
        "rate_matches_browser=true",
        "keys=KeyW+Space",
        "pads=2",
        "signals=2",
    ] {
        assert!(result.contains(expected), "missing {expected} in {result}");
    }
}

/// Readiness polls (the DevTools port file, the page's stage attribute) wait this long per try.
/// The polls are bounded by count and only wait for the browser process; nothing asserts on time.
const POLL_STEP: Duration = Duration::from_millis(25);
/// Poll tries before the driver gives up (under the page driver's own watchdog).
const POLL_TRIES: u32 = 6000;
/// Read timeout on the DevTools socket: a hang guard for a wedged browser, not a budget.
const SOCKET_HANG_GUARD: Duration = Duration::from_secs(120);

/// The DevTools port Chrome wrote into the profile (`--remote-debugging-port=0`).
fn devtools_port(profile: &Path, finished: &AtomicBool) -> Result<u16, String> {
    for _ in 0..POLL_TRIES {
        if finished.load(Ordering::Acquire) {
            return Err("page finished before DevTools was ready".into());
        }
        if let Ok(text) = std::fs::read_to_string(profile.join("DevToolsActivePort"))
            && let Some(Ok(port)) = text.lines().next().map(str::parse::<u16>)
        {
            return Ok(port);
        }
        std::thread::sleep(POLL_STEP);
    }
    Err("no DevToolsActivePort".into())
}

/// The page target's DevTools WebSocket URL, from `/json/list`.
fn page_socket_url(port: u16) -> Result<Option<String>, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    write!(
        stream,
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(SOCKET_HANG_GUARD))
        .map_err(|e| e.to_string())?;
    // Chrome's DevTools HTTP server keeps the connection open after the reply despite
    // `Connection: close`, so read the headers and exactly `Content-Length` body bytes; reading
    // to EOF would block until the browser exits.
    let mut response = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = response.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
        let n = stream.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("DevTools list closed before its headers".into());
        }
        response.extend_from_slice(&buffer[..n]);
    };
    let length = String::from_utf8_lossy(&response[..header_end])
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .ok_or("DevTools list without Content-Length")?;
    while response.len() < header_end + length {
        let n = stream.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("DevTools list closed before its body".into());
        }
        response.extend_from_slice(&buffer[..n]);
    }
    let body = &response[header_end..header_end + length];
    let targets: serde_json::Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    Ok(targets.as_array().and_then(|list| {
        list.iter()
            .find(|t| {
                t["type"] == "page"
                    && t["url"]
                        .as_str()
                        .is_some_and(|u| u.starts_with("http://127.0.0.1"))
            })
            .and_then(|t| t["webSocketDebuggerUrl"].as_str().map(str::to_owned))
    }))
}

/// One DevTools session on the probe page.
struct DevTools {
    socket: tungstenite::WebSocket<TcpStream>,
    next_id: u64,
}

impl DevTools {
    fn connect(url: &str) -> Result<Self, String> {
        let address = url
            .strip_prefix("ws://")
            .and_then(|rest| rest.split('/').next())
            .ok_or_else(|| format!("bad DevTools URL {url}"))?;
        let stream = TcpStream::connect(address).map_err(|e| e.to_string())?;
        // A hang guard only (a wedged browser must not block the test thread forever); nothing
        // asserts on how long a reply takes.
        stream
            .set_read_timeout(Some(SOCKET_HANG_GUARD))
            .map_err(|e| e.to_string())?;
        let (socket, _) = tungstenite::client(url, stream).map_err(|e| e.to_string())?;
        Ok(Self { socket, next_id: 0 })
    }

    /// Sends one command and returns its `result`, skipping unrelated messages.
    fn call(&mut self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let command = serde_json::json!({ "id": id, "method": method, "params": params });
        self.socket
            .send(tungstenite::Message::text(command.to_string()))
            .map_err(|e| e.to_string())?;
        loop {
            let message = self.socket.read().map_err(|e| e.to_string())?;
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(reply) = serde_json::from_str::<serde_json::Value>(text) else {
                continue;
            };
            if reply["id"] == id {
                if let Some(error) = reply.get("error") {
                    return Err(format!("{method}: {error}"));
                }
                return Ok(reply["result"].clone());
            }
        }
    }

    /// The page's `body[data-regia-stage]`, if set.
    fn stage(&mut self) -> Result<Option<String>, String> {
        let result = self.call(
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "document.body ? document.body.getAttribute('data-regia-stage') : null",
                "returnByValue": true,
            }),
        )?;
        Ok(result["result"]["value"].as_str().map(str::to_owned))
    }

    /// A trusted left click at page coordinates (press then release, as a real mouse sends).
    fn click(&mut self, x: f64, y: f64, trail: &mut Vec<String>) -> Result<(), String> {
        for (kind, buttons) in [("mousePressed", 1), ("mouseReleased", 0)] {
            trail.push(kind.into());
            self.call(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": kind, "x": x, "y": y, "button": "left", "buttons": buttons, "clickCount": 1,
                }),
            )?;
            trail.push(format!("{kind} acked"));
        }
        Ok(())
    }
}

/// Serves the page's `click:<n>:<x>,<y>` requests with trusted clicks until it reports `done`.
/// Returns the clicks performed; an error carries the driver's progress trail.
fn trusted_clicks(profile: &Path, finished: &AtomicBool) -> Result<u32, String> {
    let mut trail = Vec::new();
    trusted_clicks_traced(profile, finished, &mut trail)
        .map_err(|error| format!("{error} [driver: {}]", trail.join(" > ")))
}

/// [`trusted_clicks`], noting each step (port, target, connect, stages seen, click halves).
fn trusted_clicks_traced(
    profile: &Path,
    finished: &AtomicBool,
    trail: &mut Vec<String>,
) -> Result<u32, String> {
    let port = devtools_port(profile, finished)?;
    trail.push(format!("port {port}"));
    let mut url = None;
    let mut last_error = String::from("no page target");
    for _ in 0..POLL_TRIES {
        if finished.load(Ordering::Acquire) {
            return Err("page finished before its target was listed".into());
        }
        // The HTTP endpoint can refuse or cut a request while the browser starts: retry.
        match page_socket_url(port) {
            Ok(Some(found)) => {
                url = Some(found);
                break;
            }
            Ok(None) => {}
            Err(error) => last_error = error,
        }
        std::thread::sleep(POLL_STEP);
    }
    let url = url.ok_or(last_error)?;
    trail.push("target".into());
    let mut tools = DevTools::connect(&url)?;
    trail.push("connected".into());
    let mut clicks = 0u32;
    let mut last_stage = None;
    for _ in 0..POLL_TRIES {
        if finished.load(Ordering::Acquire) {
            break;
        }
        // The page posts its result right after `done`, and the page driver then closes the
        // browser: a poll can lose that race and see the socket close instead. That ends the
        // session; the clicks already made stand (the test checks the count and the page's own
        // `resume_attempts`). A failed click still fails below.
        let stage = match tools.stage() {
            Ok(stage) => stage,
            Err(error) => {
                trail.push(format!("poll ended: {error}"));
                break;
            }
        };
        if stage != last_stage {
            trail.push(format!("stage {stage:?}"));
            last_stage.clone_from(&stage);
        }
        match stage.as_deref() {
            Some("done") => break,
            Some(stage) if stage.starts_with("click:") => {
                let mut parts = stage.splitn(3, ':').skip(1);
                let n: u32 = parts
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("bad click number")?;
                if n == clicks + 1 {
                    let (x, y) = parts
                        .next()
                        .and_then(|xy| xy.split_once(','))
                        .and_then(|(x, y)| Some((x.parse::<f64>().ok()?, y.parse::<f64>().ok()?)))
                        .ok_or("bad click point")?;
                    trail.push(format!("click {n} at {x},{y}"));
                    tools.click(x, y, trail)?;
                    clicks = n;
                }
            }
            _ => {}
        }
        std::thread::sleep(POLL_STEP);
    }
    Ok(clicks)
}

#[test]
fn real_browser_trusted_click_unlocks_captures_output_and_survives_interruption() {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var_os("REGIA_WEB_AUDIO_INPUT_DIST").map(PathBuf::from);
    let chrome = std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(
            !required,
            "set REGIA_WEB_AUDIO_INPUT_DIST and REGIA_HEADLESS_CHROME"
        );
        eprintln!("trusted browser audio probe not run: dist/browser not configured");
        return;
    };
    let profile = regia_test_utils::TempDir::new("web-audio-trusted-chrome");
    let finished = Arc::new(AtomicBool::new(false));
    let driver = {
        let profile = profile.path().to_path_buf();
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || trusted_clicks(&profile, &finished))
    };
    let result = browser::run(
        &chrome,
        dist,
        "browser_audio_input",
        include_bytes!("browser_audio_input.html"),
        "trusted=1",
        &[
            "--disable-gpu",
            "--remote-debugging-port=0",
            "--autoplay-policy=document-user-activation-required",
        ],
        profile.path(),
    );
    finished.store(true, Ordering::Release);
    let clicks = driver
        .join()
        .unwrap_or_else(|_| Err("DevTools driver panicked".into()));
    let result = result.unwrap_or_else(|error| format!("driver_failed:{error}"));
    eprintln!("browser_audio_input trusted: {result} (devtools clicks: {clicks:?})");
    assert!(
        result.starts_with("ok:"),
        "{result} (devtools clicks: {clicks:?})"
    );
    assert_eq!(
        clicks,
        Ok(2),
        "two trusted clicks: unlock, then after the interruption"
    );
    for expected in [
        "audio_initial=Locked",
        "audio_after=Locked",
        "synthetic_refusals=3",
        "trusted=1",
        "released=2",
        "stale_discarded=6",
        "interruptions=1",
        "burst=2",
        "resume_attempts=2",
    ] {
        assert!(result.contains(expected), "missing {expected} in {result}");
    }
}

#[test]
fn real_browser_hide_rebuild_resumes_without_gesture_and_relocks_on_interruption() {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var_os("REGIA_WEB_AUDIO_INPUT_DIST").map(PathBuf::from);
    let chrome = std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(
            !required,
            "set REGIA_WEB_AUDIO_INPUT_DIST and REGIA_HEADLESS_CHROME"
        );
        eprintln!("rebuild browser audio probe not run: dist/browser not configured");
        return;
    };
    let profile = regia_test_utils::TempDir::new("web-audio-rebuild-chrome");
    let finished = Arc::new(AtomicBool::new(false));
    let driver = {
        let profile = profile.path().to_path_buf();
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || trusted_clicks(&profile, &finished))
    };
    let result = browser::run(
        &chrome,
        dist,
        "browser_audio_input",
        include_bytes!("browser_audio_input.html"),
        "rebuild=1",
        &[
            "--disable-gpu",
            "--remote-debugging-port=0",
            "--autoplay-policy=document-user-activation-required",
        ],
        profile.path(),
    );
    finished.store(true, Ordering::Release);
    let clicks = driver
        .join()
        .unwrap_or_else(|_| Err("DevTools driver panicked".into()));
    let result = result.unwrap_or_else(|error| format!("driver_failed:{error}"));
    eprintln!("browser_audio_input rebuild: {result} (devtools clicks: {clicks:?})");
    assert!(
        result.starts_with("ok:"),
        "{result} (devtools clicks: {clicks:?})"
    );
    assert_eq!(
        clicks,
        Ok(2),
        "two trusted clicks only: initial unlock and recovery after interruption (zero clicks across hide/rebuild/show)"
    );
    for expected in [
        "audio_initial=Locked",
        "audio_after=Locked",
        "rebuild=1",
        "interruptions=1",
        "denials=0",
        "burst=2",
    ] {
        assert!(result.contains(expected), "missing {expected} in {result}");
    }
}
