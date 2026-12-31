// SPDX-License-Identifier: MPL-2.0
//! The browser half of `web_game_ticks_and_tears_down` and `web_task_yields_and_cancels` (spec 141 § 12,
//! plan W01 core proof, ADR-11334).
//!
//! Serves the wasm-bindgen output of this crate from a loopback server, opens it in a private browser
//! profile, and checks the JSON report `run_self_test` posts back: the fixture game ticked on real
//! animation frames, a cooperative task progressed across frames, cancellation prevented installation,
//! and after teardown neither a stray frame callback nor a late browser completion ticked the game.
//!
//! Needs a browser and a built module, so it is `#[ignore]`d in plain `cargo test`. Run it with
//! `--ignored` and these variables; a missing one FAILS the test (never a silent skip):
//!
//! - `REGIA_WEB_GAME_BROWSER` (optional): `chromium` (default: Chrome, Chromium, Edge or the Chrome
//!   headless shell), `firefox` (headless) or `safari` (macOS, opened in the background with `open`);
//! - `REGIA_WEB_GAME_CHROME`: the Chromium-family binary, for `chromium`;
//! - `REGIA_WEB_GAME_FIREFOX`: the Firefox binary, for `firefox`;
//! - `REGIA_WEB_GAME_PKG`: the `wasm-bindgen --target web` output directory holding
//!   `regia_web_game.js` and `regia_web_game_bg.wasm`;
//! - `REGIA_WEB_GAME_CHROME_LIBS` (optional): extra shared-library directory for the browser.
//!
//! The page also posts `navigator.userAgent`, printed as `browser user agent:` for the evidence log.
//! The watchdog only stops a hung browser; it is not a performance bar.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// A fresh per-test directory: process id plus a counter, as `regia_test_utils::unique_temp_dir` does.
/// Not that crate itself: it links the whole engine (umbrella and renderer) into this small crate's test
/// build (ADR-11334). Removed when dropped.
struct ProfileDir(PathBuf);

impl ProfileDir {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(error) = std::fs::create_dir_all(&dir) {
            panic!("create {}: {error}", dir.display());
        }
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const WATCHDOG: Duration = Duration::from_secs(240);
const MODULE: &str = "regia_web_game";

/// The page: imports the generated module, runs the Rust self-test and posts its report.
const PAGE: &str = "<!doctype html><meta charset=utf-8><title>regia_web_game self-test</title>\
<script type=module>\
import init, { run_self_test } from './regia_web_game.js';\
await fetch('/agent', { method: 'POST', body: navigator.userAgent });\
let report;\
try { await init(); report = await run_self_test(); }\
catch (e) { report = JSON.stringify({ ok: false, failures: ['module_error:' + String(e)] }); }\
await fetch('/result', { method: 'POST', body: report });\
</script>";

/// The page: tears a game down while the page is hidden, then on a page that hides during the teardown.
/// `document.hidden` and the frame callbacks are the page's own stand-ins (a hidden page's callbacks are
/// never called), so the case needs no window to hide; the game never ticks.
const HIDDEN_TEARDOWN_PAGE: &str = "<!doctype html><meta charset=utf-8><title>regia_web_game hidden teardown</title>\
<script type=module>\
import init, { start_fixture, teardown } from './regia_web_game.js';\
const failures = [];\
try {\
  await init();\
  window.requestAnimationFrame = () => 1;\
  for (const hides_after of [0, 300]) {\
    const game = await start_fixture(0);\
    let hidden = hides_after === 0;\
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });\
    setTimeout(() => { hidden = true; }, hides_after);\
    const hung = new Promise((done) => setTimeout(() => done('hung'), 10000));\
    const status = await Promise.race([teardown(game), hung]);\
    if (!hidden || !status.includes('\"state\":\"destroyed\"')) failures.push(`hides after ${hides_after} ms: ${status}`);\
  }\
} catch (e) { failures.push('module_error:' + String(e)); }\
await fetch('/result', { method: 'POST', body: JSON.stringify({ failures }) });\
</script>";

/// The browser family `REGIA_WEB_GAME_BROWSER` selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Browser {
    /// Chrome, Chromium, Edge or the Chrome headless shell (`REGIA_WEB_GAME_CHROME`).
    Chromium,
    /// Firefox, headless (`REGIA_WEB_GAME_FIREFOX`).
    Firefox,
    /// Safari on macOS, opened in the background through `open` (the user's own profile).
    Safari,
}

fn browser_kind() -> Browser {
    match std::env::var("REGIA_WEB_GAME_BROWSER").as_deref() {
        Err(_) | Ok("") | Ok("chromium") | Ok("chrome") | Ok("edge") => Browser::Chromium,
        Ok("firefox") => Browser::Firefox,
        Ok("safari") => Browser::Safari,
        Ok(other) => {
            panic!("REGIA_WEB_GAME_BROWSER={other}: expected chromium, firefox or safari")
        }
    }
}

/// The command that opens `url` in `kind` with a private profile under `profile` (Safari has none).
fn browser_command(kind: Browser, url: &str, profile: &Path) -> Command {
    let user_data = profile.join("user-data");
    match kind {
        Browser::Chromium => {
            let mut command = Command::new(env_path("REGIA_WEB_GAME_CHROME"));
            command
                .args([
                    "--headless",
                    "--no-sandbox",
                    "--disable-dev-shm-usage",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-gpu",
                    "--enable-logging=stderr",
                ])
                .arg(format!("--user-data-dir={}", user_data.display()))
                .arg(url);
            command
        }
        Browser::Firefox => {
            if let Err(error) = std::fs::create_dir_all(&user_data) {
                panic!("create {}: {error}", user_data.display());
            }
            let mut command = Command::new(env_path("REGIA_WEB_GAME_FIREFOX"));
            command
                .args(["--headless", "--no-remote", "--profile"])
                .arg(&user_data)
                .arg(url);
            command
        }
        Browser::Safari => {
            let mut command = Command::new("/usr/bin/open");
            command.args(["-g", "-a", "Safari", url]);
            command
        }
    }
}

/// Best effort: closes the Safari tabs this test opened (the `open` child exits at once).
fn close_safari_tabs(address: &str) {
    let script = format!(
        "tell application \"Safari\" to close (every tab of every window whose URL starts with \"http://{address}/\")"
    );
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn env_path(name: &str) -> PathBuf {
    match std::env::var_os(name) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => panic!("{name} is not set: this browser check needs it and fails instead of skipping"),
    }
}

fn request(stream: &mut TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            return Ok((String::new(), Vec::new()));
        }
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        if bytes.len() > 16 * 1024 {
            return Ok((String::new(), Vec::new()));
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
        .min(64 * 1024);
    while bytes.len() < header_end + length {
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
    let end = bytes.len().min(header_end + length);
    Ok((path, bytes[header_end..end].to_vec()))
}

fn serve(
    mut stream: TcpStream,
    page: &str,
    pkg: &Path,
    results: &mpsc::Sender<String>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(WATCHDOG))?;
    let (path, body) = request(&mut stream)?;
    let (status, kind, content) = match path.as_str() {
        "/" | "/index.html" => ("200 OK", "text/html", page.as_bytes().to_vec()),
        "/regia_web_game.js" => (
            "200 OK",
            "text/javascript",
            std::fs::read(pkg.join(format!("{MODULE}.js")))?,
        ),
        "/regia_web_game_bg.wasm" => (
            "200 OK",
            "application/wasm",
            std::fs::read(pkg.join(format!("{MODULE}_bg.wasm")))?,
        ),
        "/agent" => {
            println!("browser user agent: {}", String::from_utf8_lossy(&body));
            ("200 OK", "text/plain", b"ok".to_vec())
        }
        "/result" => {
            let _ = results.send(String::from_utf8_lossy(&body).into_owned());
            ("200 OK", "text/plain", b"ok".to_vec())
        }
        _ => ("404 Not Found", "text/plain", Vec::new()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content.len()
    )?;
    stream.write_all(&content)
}

/// Opens `page` in the selected browser and returns the report it posts.
fn run_page(page: &'static str) -> String {
    let kind = browser_kind();
    let pkg = env_path("REGIA_WEB_GAME_PKG");
    for file in [format!("{MODULE}.js"), format!("{MODULE}_bg.wasm")] {
        assert!(pkg.join(&file).is_file(), "missing {}", pkg.join(&file).display());
    }
    let profile = ProfileDir::new("web-game-browser");
    let listener = match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(listener) => listener,
        Err(error) => panic!("bind loopback: {error}"),
    };
    let address = match listener.local_addr() {
        Ok(address) => address,
        Err(error) => panic!("loopback address: {error}"),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let (send, receive) = mpsc::channel();
    let server_pkg = pkg.clone();
    let server = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stopped.load(Ordering::Acquire) {
                break;
            }
            // One thread per connection: a browser's idle speculative connection must not stall
            // the page's own requests behind it.
            if let Ok(stream) = stream {
                let pkg = server_pkg.clone();
                let send = send.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, page, &pkg, &send);
                });
            }
        }
    });
    let stderr_path = profile.path().join("browser-stderr.log");
    let mut command = browser_command(kind, &format!("http://{address}/"), profile.path());
    command.stdout(Stdio::null());
    if let Some(libs) = std::env::var_os("REGIA_WEB_GAME_CHROME_LIBS") {
        command.env("LD_LIBRARY_PATH", libs);
    }
    match std::fs::File::create(&stderr_path) {
        Ok(file) => {
            command.stderr(file);
        }
        Err(_) => {
            command.stderr(Stdio::null());
        }
    }
    let result = match command.spawn() {
        Ok(mut child) => {
            let result = receive.recv_timeout(WATCHDOG);
            let _ = child.kill();
            let _ = child.wait();
            result.map_err(|error| error.to_string())
        }
        Err(error) => Err(format!("start {kind:?} browser: {error}")),
    };
    if kind == Browser::Safari {
        close_safari_tabs(&address.to_string());
    }
    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(address);
    let _ = server.join();
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!(
                "no report from the browser: {error}\nbrowser stderr:\n{}",
                stderr.chars().take(6000).collect::<String>()
            );
        }
    };
    println!("browser ({kind:?}) report: {report}");
    report
}

#[test]
#[ignore = "needs a browser and the wasm-bindgen module: set REGIA_WEB_GAME_PKG and the browser variables, run with --ignored"]
fn browser_web_game_ticks_tears_down_and_yields() {
    let report = run_page(PAGE);
    if let Ok(out) = std::env::var("REGIA_WEB_GAME_REPORT") {
        let _ = std::fs::write(out, &report);
    }
    assert!(
        report.contains("\"ok\":true"),
        "browser self-test failed: {report}"
    );
    assert!(report.contains("\"failures\":[]"), "{report}");
    assert!(report.contains("\"startups\":1"), "{report}");
}

/// A page that is hidden, or hides while the teardown waits, gets no animation frame; the teardown still
/// resolves with the game destroyed.
#[test]
#[ignore = "needs a browser and the wasm-bindgen module: set REGIA_WEB_GAME_PKG and the browser variables, run with --ignored"]
fn browser_web_game_teardown_ends_on_a_hidden_page() {
    let report = run_page(HIDDEN_TEARDOWN_PAGE);
    assert_eq!(report, "{\"failures\":[]}");
}
