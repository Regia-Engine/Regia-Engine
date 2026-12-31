// SPDX-License-Identifier: MPL-2.0
//! Browser acceptance of spec 141 § 4 (plan W07) against the **optimized** artifacts.
//!
//! These checks need a browser and the built artifacts, so they are `#[ignore]`d in a plain `cargo test` and
//! run with `--ignored`; when run they fail (never skip) if anything is missing:
//!
//! - `REGIA_WEB_THREADS_ARTIFACTS`: a directory with `single/` and `threaded/` (wasm-bindgen `--target web
//!   --out-name game` output after wasm-opt, plus `threaded/worker.js` from `resources::worker_module`).
//! - `REGIA_WEB_CHROME`: the browser binary (its libraries on `LD_LIBRARY_PATH` if needed). Despite the
//!   name it may be any of the kinds below.
//! - `REGIA_WEB_BROWSER_KIND` (optional): `chrome-headless-shell` (default), `chrome` (a full Chrome or Edge,
//!   run with `--headless=new`), `firefox` (run with `--headless` and a fresh profile) or `webdriver`
//!   (`REGIA_WEB_CHROME` is then a W3C WebDriver server binary: `safaridriver`, `geckodriver`,
//!   `chromedriver` or `msedgedriver`; the check starts it on a free loopback port, opens one session per
//!   page load with the `alwaysMatch` capabilities in `REGIA_WEB_WEBDRIVER_CAPS` (a JSON object, default
//!   `{"browserName":"safari"}`), navigates, and deletes the session). Any other value fails.
//! - `REGIA_WEB_THREADS_CARGO_TARGET` (artifact check only): the one cargo target directory both variants
//!   were built in.
//!
//! The driver is a std-only HTTP server on 127.0.0.1 serving the fixture page with or without the
//! cross-origin isolation headers; the page posts its JSON report back to `/result`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use regia_web_jobs::artifact::{inspect, single_problems, threaded_problems};
use regia_web_jobs::fixture::FixtureGame;
use regia_web_jobs::resources::{ISOLATION_HEADERS, LOADER_PROBE};
use regia_web_jobs::{CooperativeExecutor, recipe};
use serde_json::Value;

const FIXTURE: &str = include_str!("browser/fixture.html");

fn required(name: &str) -> PathBuf {
    match std::env::var_os(name) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => panic!("{name} is required for this browser check (see the file docs); refusing to skip"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Headers {
    Isolated,
    Plain,
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn respond(s: &mut TcpStream, status: &str, ctype: &str, headers: Headers, body: &[u8]) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    if headers == Headers::Isolated {
        for (k, v) in ISOLATION_HEADERS {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("Cross-Origin-Resource-Policy: same-origin\r\n");
    }
    head.push_str("\r\n");
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(body);
}

fn handle(mut s: TcpStream, root: &Path, headers: Headers, tx: &mpsc::Sender<String>) {
    let Ok(clone) = s.try_clone() else { return };
    let mut r = BufReader::new(clone);
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let path = target.split('?').next().unwrap_or("/");
    if method == "POST" && path == "/result" {
        let mut body = vec![0; len];
        if r.read_exact(&mut body).is_ok() {
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
        }
        respond(&mut s, "204 No Content", "text/plain", headers, b"");
        return;
    }
    if path == "/" || path == "/index.html" {
        let page = FIXTURE.replace("{{PROBE}}", LOADER_PROBE);
        respond(&mut s, "200 OK", content_type("x.html"), headers, page.as_bytes());
        return;
    }
    let rel = path.trim_start_matches('/');
    if rel.split('/').any(|c| c == ".." || c.is_empty()) {
        respond(&mut s, "404 Not Found", "text/plain", headers, b"");
        return;
    }
    match std::fs::read(root.join(rel)) {
        Ok(bytes) => respond(&mut s, "200 OK", content_type(rel), headers, &bytes),
        Err(_) => respond(&mut s, "404 Not Found", "text/plain", headers, b""),
    }
}

static NEXT: AtomicU32 = AtomicU32::new(0);

/// `REGIA_WEB_BROWSER_KIND`, `chrome-headless-shell` when unset.
fn browser_kind() -> String {
    std::env::var("REGIA_WEB_BROWSER_KIND").unwrap_or_else(|_| "chrome-headless-shell".to_owned())
}

/// Load the fixture page once and return its posted report.
fn run_page(headers: Headers, query: &str) -> Value {
    let root = required("REGIA_WEB_THREADS_ARTIFACTS");
    let chrome = required("REGIA_WEB_CHROME");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or_else(|e| panic!("addr: {e}"));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let (root, tx) = (root.clone(), tx.clone());
            std::thread::spawn(move || handle(s, &root, headers, &tx));
        }
    });
    let profile = std::env::temp_dir().join(format!(
        "regia-web-threads-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let url = format!("http://127.0.0.1:{port}/index.html?{query}");
    let kind = browser_kind();
    if kind == "webdriver" {
        let session = WebDriverSession::start(&chrome);
        session.navigate(&url);
        let body = rx.recv_timeout(Duration::from_secs(300));
        drop(session);
        return parse_report(&url, body);
    }
    let mut cmd = Command::new(&chrome);
    match kind.as_str() {
        kind @ ("chrome-headless-shell" | "chrome") => {
            if kind == "chrome" {
                cmd.arg("--headless=new");
            }
            cmd.args([
                "--no-sandbox",
                "--disable-gpu",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-extensions",
            ])
            .arg(format!("--user-data-dir={}", profile.display()));
        }
        "firefox" => {
            std::fs::create_dir_all(&profile)
                .unwrap_or_else(|e| panic!("profile {}: {e}", profile.display()));
            cmd.args(["--headless", "--no-remote", "--profile"]).arg(&profile);
        }
        other => panic!(
            "REGIA_WEB_BROWSER_KIND={other} is not chrome-headless-shell, chrome, firefox or webdriver"
        ),
    }
    let mut child = cmd
        .arg(&url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("start {}: {e}", chrome.display()));
    // A hung browser fails the check; the page's own progress needs no clock.
    let body = rx.recv_timeout(Duration::from_secs(300));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&profile);
    parse_report(&url, body)
}

/// Decode the page's posted report (or fail the check when none arrived).
fn parse_report(url: &str, body: Result<String, mpsc::RecvTimeoutError>) -> Value {
    let body = body.unwrap_or_else(|e| panic!("no report from {url}: {e}"));
    eprintln!("{url}\n{body}");
    let mut v: Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("report json: {e}"));
    // The page passes the module's reports through as raw strings (64-bit hashes survive exactly).
    for key in ["result", "threaded_instance"] {
        if let Some(raw) = v.get(key).and_then(Value::as_str) {
            let inner: Value = serde_json::from_str(raw).unwrap_or_else(|e| panic!("{key} json: {e}"));
            v[key] = inner;
        }
    }
    assert!(v.get("error").is_none(), "page error: {}", v["error"]);
    v
}

/// One HTTP/1.1 exchange with a loopback WebDriver server: the status code and the JSON body (`Null` if empty).
fn webdriver_call(port: u16, method: &str, path: &str, body: &Value) -> Result<(u16, Value), String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("connect: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(300)));
    let payload = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    s.write_all(request.as_bytes())
        .map_err(|e| format!("send: {e}"))?;
    // The body is framed by `Content-Length` or chunks: drivers keep the connection open (chromedriver ignores
    // `Connection: close`), so reading to the end of the stream would wait for the read timeout.
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).map_err(|e| format!("read: {e}"))?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("bad status line {line:?}"))?;
    let (mut len, mut chunked) = (None, false);
    loop {
        let mut h = String::new();
        r.read_line(&mut h).map_err(|e| format!("read: {e}"))?;
        if h == "\r\n" || h.is_empty() {
            break;
        }
        let h = h.to_ascii_lowercase();
        if let Some(v) = h.strip_prefix("content-length:") {
            len = v.trim().parse::<usize>().ok();
        } else if h.starts_with("transfer-encoding:") && h.contains("chunked") {
            chunked = true;
        }
    }
    let content = if chunked {
        read_chunked(&mut r)?
    } else if let Some(n) = len {
        let mut body = vec![0; n];
        r.read_exact(&mut body).map_err(|e| format!("read body: {e}"))?;
        body
    } else {
        let mut body = Vec::new();
        r.read_to_end(&mut body).map_err(|e| format!("read body: {e}"))?;
        body
    };
    let text = String::from_utf8_lossy(&content);
    if text.trim().is_empty() {
        return Ok((status, Value::Null));
    }
    serde_json::from_str(&text)
        .map(|v| (status, v))
        .map_err(|e| format!("json {e}: {text}"))
}

/// Read an HTTP/1.1 chunked body up to and including its last (zero-size) chunk and trailer.
fn read_chunked(r: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size = String::new();
        r.read_line(&mut size)
            .map_err(|e| format!("read chunk size: {e}"))?;
        let n = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|e| format!("chunk size {size:?}: {e}"))?;
        if n == 0 {
            loop {
                let mut trailer = String::new();
                r.read_line(&mut trailer)
                    .map_err(|e| format!("read trailer: {e}"))?;
                if trailer == "\r\n" || trailer.is_empty() {
                    return Ok(out);
                }
            }
        }
        let start = out.len();
        out.resize(start + n, 0);
        r.read_exact(&mut out[start..])
            .map_err(|e| format!("read chunk: {e}"))?;
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf)
            .map_err(|e| format!("read chunk end: {e}"))?;
    }
}

/// A W3C WebDriver server process and one session on it (the `webdriver` kind). Dropping it deletes the
/// session (closing the browser window) and stops the server, also when a check panics.
struct WebDriverSession {
    driver: Option<Child>,
    port: u16,
    id: String,
}

impl WebDriverSession {
    /// Start the server binary on a free loopback port and open a session with `REGIA_WEB_WEBDRIVER_CAPS`.
    fn start(binary: &Path) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .unwrap_or_else(|e| panic!("free port: {e}"));
        let name = binary
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let mut cmd = Command::new(binary);
        // chromedriver and msedgedriver (its Edge build) take `--port=N` only; safaridriver and geckodriver
        // take `--port N`.
        if name.contains("chromedriver") || name.contains("msedgedriver") {
            cmd.arg(format!("--port={port}"));
        } else {
            cmd.args(["--port", &port.to_string()]);
        }
        let driver = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("start {}: {e}", binary.display()));
        let caps: Value = match std::env::var("REGIA_WEB_WEBDRIVER_CAPS") {
            Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("REGIA_WEB_WEBDRIVER_CAPS is not JSON: {e}")),
            _ => serde_json::json!({ "browserName": "safari" }),
        };
        Self::open(port, Some(driver), caps)
    }

    /// Wait for the server on `port` to answer `/status`, then open a session with `caps` (`alwaysMatch`).
    fn open(port: u16, driver: Option<Child>, caps: Value) -> Self {
        let mut session = Self {
            driver,
            port,
            id: String::new(),
        };
        // Readiness is polled on the server's own `/status` (a bounded number of tries), not assumed after a delay.
        let ready = (0..600).any(|_| {
            if webdriver_call(port, "GET", "/status", &Value::Null).is_ok_and(|(code, _)| code == 200) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
            false
        });
        assert!(
            ready,
            "the WebDriver server never answered /status on port {port}"
        );
        assert!(
            caps.is_object(),
            "WebDriver capabilities must be a JSON object: {caps}"
        );
        let req = serde_json::json!({ "capabilities": { "alwaysMatch": caps } });
        let (code, v) =
            webdriver_call(port, "POST", "/session", &req).unwrap_or_else(|e| panic!("new session: {e}"));
        let id = v["value"]["sessionId"].as_str().unwrap_or_default();
        // Safari's refusal when remote automation is off arrives here as `session not created`.
        assert!(code == 200 && !id.is_empty(), "new session refused ({code}): {v}");
        session.id = id.to_owned();
        eprintln!(
            "webdriver session {} capabilities {}",
            session.id, v["value"]["capabilities"]
        );
        session
    }

    /// Navigate the session's window (returns after the page's load event; the report arrives later).
    fn navigate(&self, url: &str) {
        let path = format!("/session/{}/url", self.id);
        let (code, v) = webdriver_call(self.port, "POST", &path, &serde_json::json!({ "url": url }))
            .unwrap_or_else(|e| panic!("navigate {url}: {e}"));
        assert_eq!(code, 200, "navigate {url}: {v}");
    }
}

impl Drop for WebDriverSession {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            let _ = webdriver_call(
                self.port,
                "DELETE",
                &format!("/session/{}", self.id),
                &Value::Null,
            );
        }
        if let Some(driver) = &mut self.driver {
            let _ = driver.kill();
            let _ = driver.wait();
        }
    }
}

fn native_report(seed: u64) -> Value {
    let mut g = FixtureGame::new(seed);
    let mut ex = CooperativeExecutor::new(4);
    for _ in 0..FixtureGame::TICKS * 4 {
        if g.frame(&mut ex) {
            break;
        }
    }
    serde_json::to_value(g.report()).unwrap_or_default()
}

fn assert_single_once(v: &Value, reason: &str) {
    assert_eq!(v["single_starts"], 1, "single selected exactly once");
    assert_eq!(v["game_inits"], 1, "the game initialized exactly once");
    assert_eq!(v["first_init"], true);
    assert_eq!(v["second_init_refused"], true);
    let r = &v["result"];
    assert_eq!(r["built_as"], "single");
    assert_eq!(r["shared_memory"], false);
    assert_eq!(r["startup"]["reason"], reason);
    assert_eq!(r["report"], native_report(7));
}

#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_real_workers_complete() {
    let v = run_page(Headers::Isolated, "seed=7");
    assert_eq!(v["cross_origin_isolated"], true);
    assert_eq!(v["first"], "threaded");
    assert_eq!(v["steps"], serde_json::json!([["threaded", "ready"]]));
    let r = &v["result"];
    assert_eq!(r["built_as"], "threaded");
    assert_eq!(r["shared_memory"], true, "linear memory is a SharedArrayBuffer");
    let run = &r["run"];
    assert_eq!(run["ran_on_main"], 0, "no installed job ran on the main thread");
    let execs = run["executors"].as_array().cloned().unwrap_or_default();
    assert!(
        !execs.is_empty() && execs.iter().all(|e| e.as_u64().is_some_and(|n| n >= 1)),
        "{execs:?}"
    );
    let report = &r["report"];
    let order: Vec<u64> = report["install_order"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        !order.is_empty() && order.windows(2).all(|w| w[0] < w[1]),
        "ordered completions: {order:?}"
    );
    let pool = &r["pool"];
    let spawned = pool["spawned"].as_u64().unwrap_or(0);
    assert!(spawned >= 1);
    assert_eq!(pool["ready"].as_u64(), Some(spawned));
    assert_eq!(
        pool["closed"].as_u64(),
        Some(spawned),
        "every worker destroyed its thread state"
    );
    assert_eq!(
        pool["terminated"].as_u64(),
        Some(spawned),
        "every worker torn down"
    );
    assert_eq!(
        v["main_atomics_wait_calls"], 0,
        "the main thread never called Atomics.wait"
    );
    assert_eq!(v["game_inits"], 1);
    assert_eq!(v["single_starts"], 0);
}

#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_headers_missing_falls_back() {
    // 1. No COOP/COEP: the loader picks single before instantiating anything.
    let v = run_page(Headers::Plain, "seed=7");
    assert_eq!(v["cross_origin_isolated"], false);
    assert_eq!(v["first"], "single");
    assert_eq!(v["steps"], serde_json::json!([["single", "ready"]]));
    assert_single_once(&v, "not_isolated");
    // 2. Isolated, but shared memory blocked (fixture injection): single, never the shared module.
    let v = run_page(Headers::Isolated, "seed=7&block_sab=1");
    assert_eq!(v["cross_origin_isolated"], true);
    assert_eq!(v["caps"]["shared_memory"], false);
    assert_eq!(v["first"], "single");
    assert_eq!(v["steps"], serde_json::json!([["single", "ready"]]));
    assert_single_once(&v, "shared_memory_blocked");
    // 3. Isolated, workers fail to bootstrap (their module 404s): the shared instance is torn down, single once.
    let v = run_page(Headers::Isolated, "seed=7&fail_worker=1");
    assert_eq!(v["first"], "threaded");
    assert_eq!(
        v["steps"],
        serde_json::json!([["threaded", "fallback"], ["single", "ready"]])
    );
    let t = &v["threaded_instance"];
    assert_eq!(t["built_as"], "threaded");
    assert_eq!(
        t["startup"]["game_inits"], 0,
        "no game on the failed shared instance"
    );
    assert_eq!(t["startup"]["threaded_torn_down"], 1);
    let spawned = t["pool"]["spawned"].as_u64().unwrap_or(0);
    assert!(spawned >= 1);
    assert_eq!(
        t["pool"]["terminated"].as_u64(),
        Some(spawned),
        "failed workers terminated"
    );
    assert_single_once(&v, "worker_bootstrap_failed");
}

#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_state_matches_single() {
    for seed in ["7", "1234567"] {
        let t = run_page(Headers::Isolated, &format!("seed={seed}"));
        let s = run_page(Headers::Plain, &format!("seed={seed}"));
        assert_eq!(t["result"]["built_as"], "threaded");
        assert_eq!(s["result"]["built_as"], "single");
        let (tr, sr) = (&t["result"]["report"], &s["result"]["report"]);
        assert_eq!(
            tr, sr,
            "same seed, same state and installation order in both artifacts"
        );
        assert_eq!(*tr, native_report(seed.parse().unwrap_or(0)));
        let cancelled: Vec<&Value> = tr["cancelled"].as_array().into_iter().flatten().collect();
        assert!(!cancelled.is_empty(), "the script cancels jobs");
        let installed = tr["install_order"].as_array().cloned().unwrap_or_default();
        assert!(
            cancelled.iter().all(|c| !installed.contains(c)),
            "no cancelled job installed"
        );
    }
}

/// A job that traps its worker's instance (panic=abort `unreachable`) installs as an error in
/// its turn, and every later job still installs in submission order (no stalled head); the trapped worker
/// retires and shutdown still completes.
#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_faulting_job_does_not_stall_installation() {
    const ECHOES: u64 = 16;
    let v = run_page(Headers::Isolated, &format!("fault={ECHOES}"));
    assert_eq!(v["steps"], serde_json::json!([["threaded", "ready"]]));
    assert_eq!(v["fault_started"], true);
    let r = &v["result"];
    assert_eq!(r["built_as"], "threaded");
    let probe = &r["fault_probe"];
    let mut want = vec![serde_json::json!([0, "fault", "web_job_faulted"])];
    want.extend((1..=ECHOES).map(|seq| serde_json::json!([seq, "echo", "ok"])));
    assert_eq!(
        probe["installed"],
        Value::Array(want),
        "the faulted job installs as an error and the rest follow in order: {probe}"
    );
    assert_eq!(probe["in_flight"], 0);
    let pool = &r["pool"];
    let spawned = pool["spawned"].as_u64().unwrap_or(0);
    assert!(spawned >= 1, "{pool}");
    assert_eq!(pool["faulted"], 1, "the trapped worker retired: {pool}");
    // The trapped worker answers `fault` (its thread state is abandoned); every other one destroys and closes.
    assert_eq!(pool["closed"].as_u64(), Some(spawned - 1), "{pool}");
    assert_eq!(pool["terminated"].as_u64(), Some(spawned), "{pool}");
    assert_eq!(v["main_atomics_wait_calls"], 0);
}

/// Asserts that a probe of `echoes` plain jobs installed them all in submission order, each with an outcome
/// that `allowed` lists.
fn assert_echoes(v: &Value, echoes: u64, allowed: &[&str]) {
    assert_eq!(v["steps"], serde_json::json!([["threaded", "ready"]]));
    assert_eq!(v["echo_started"], true);
    let probe = &v["result"]["fault_probe"];
    assert_eq!(probe["in_flight"], 0, "every job installed: {probe}");
    let installed = probe["installed"].as_array().cloned().unwrap_or_default();
    let seqs: Vec<Option<u64>> = installed.iter().map(|job| job[0].as_u64()).collect();
    let want: Vec<Option<u64>> = (0..echoes).map(Some).collect();
    assert_eq!(seqs, want, "{probe}");
    assert!(
        installed
            .iter()
            .all(|job| job[2].as_str().is_some_and(|outcome| allowed.contains(&outcome))),
        "{probe}"
    );
    assert_eq!(v["main_atomics_wait_calls"], 0);
}

/// Terminating a pool whose jobs were posted and not taken gives their cells back: the page's next pool
/// runs its jobs.
#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_terminated_pool_gives_its_cells_back() {
    let v = run_page(Headers::Isolated, "respawn=8");
    assert_eq!(v["cells_full"], true);
    assert_eq!(v["respawned"], true);
    assert_echoes(&v, 8, &["ok"]);
    assert_eq!(v["result"]["pool"]["closed"], 2, "{}", v["result"]["pool"]);
}

/// An `error` event from a worker of a ready pool retires that worker, once, and the pool goes on: every job
/// installs (the one it was running may have faulted), and shutdown completes.
#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_worker_error_after_ready_retires_that_worker() {
    for query in ["worker_error=32", "worker_error=32&running=1"] {
        let v = run_page(Headers::Isolated, query);
        assert_echoes(&v, 32, &["ok", "web_job_faulted"]);
        let pool = &v["result"]["pool"];
        let spawned = pool["spawned"].as_u64().unwrap_or(0);
        assert_eq!(pool["faulted"], 1, "{pool}");
        assert_eq!(pool["closed"].as_u64(), Some(spawned - 1), "{pool}");
        assert_eq!(pool["terminated"].as_u64(), Some(spawned), "{pool}");
        assert!(v["result"]["failure"].is_null(), "{}", v["result"]["failure"]);
    }
}

/// Shutting down while the workers still bootstrap is not complete at once; every worker
/// finishes its bootstrap, destroys its thread state and answers `closed` before the pool is terminated.
#[test]
#[ignore = "needs headless Chrome and the built artifacts (REGIA_WEB_CHROME, REGIA_WEB_THREADS_ARTIFACTS)"]
fn web_threads_shutdown_while_starting_waits_for_every_worker() {
    let v = run_page(Headers::Isolated, "early_shutdown=1");
    assert_eq!(v["first"], "threaded");
    assert_eq!(v["steps"], serde_json::json!([["threaded", "early_shutdown"]]));
    assert_eq!(
        v["early_shutdown_first"], false,
        "not closed before any worker answered"
    );
    assert!(
        v["early_shutdown_frames"].as_u64().is_some_and(|n| n < 5000),
        "shutdown completed: {}",
        v["early_shutdown_frames"]
    );
    let pool = &v["result"]["pool"];
    let spawned = pool["spawned"].as_u64().unwrap_or(0);
    assert!(spawned >= 1, "{pool}");
    assert_eq!(
        pool["closed"].as_u64(),
        Some(spawned),
        "every worker answered closed before termination: {pool}"
    );
    assert_eq!(pool["terminated"].as_u64(), Some(spawned), "{pool}");
    assert_eq!(v["main_atomics_wait_calls"], 0);
}

#[test]
#[ignore = "needs the built artifacts (REGIA_WEB_THREADS_ARTIFACTS, REGIA_WEB_THREADS_CARGO_TARGET)"]
fn web_threads_optimized_artifacts_validate() {
    let root = required("REGIA_WEB_THREADS_ARTIFACTS");
    let target = required("REGIA_WEB_THREADS_CARGO_TARGET");
    let read = |p: PathBuf| std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let t = inspect(&read(root.join("threaded/game_bg.wasm"))).unwrap_or_else(|e| panic!("threaded: {e:?}"));
    let s = inspect(&read(root.join("single/game_bg.wasm"))).unwrap_or_else(|e| panic!("single: {e:?}"));
    eprintln!("threaded {t:?}\nsingle {s:?}");
    assert_eq!(threaded_problems(&t), Vec::<String>::new());
    assert_eq!(single_problems(&s), Vec::<String>::new());
    // The optimized threaded bytes (after wasm-opt) still declare the thread features.
    for f in ["+atomics", "+bulk-memory"] {
        assert!(
            t.features.iter().any(|x| x == f),
            "optimized threaded module lost {f}: {:?}",
            t.features
        );
    }
    for e in ["__wbindgen_start", "__wbindgen_thread_destroy"] {
        assert!(
            t.exports.iter().any(|x| x == e),
            "the glue calls {e}: {:?}",
            t.exports
        );
    }
    assert!(
        root.join("threaded/worker.js").is_file(),
        "generated worker resource"
    );
    assert!(!root.join("single/worker.js").exists(), "single ships no worker");
    // One target directory, two profile directories: neither cargo output overwrote the other.
    let name = "examples/web_threads_fixture";
    let st = recipe::recipe(
        regia_web_jobs::Variant::Single,
        "regia_web_jobs",
        Some("web_threads_fixture"),
    );
    let tt = recipe::recipe(
        regia_web_jobs::Variant::Threaded,
        "regia_web_jobs",
        Some("web_threads_fixture"),
    );
    let raw_s = read(target.join(st.cargo_output(name)));
    let raw_t = read(target.join(tt.cargo_output(name)));
    let (fs, ft) = (inspect(&raw_s), inspect(&raw_t));
    let (Ok(fs), Ok(ft)) = (fs, ft) else {
        panic!("raw outputs unreadable")
    };
    assert!(
        fs.memory().is_some_and(|m| !m.shared),
        "raw single output is the non-shared build"
    );
    assert!(
        ft.imported_memory.is_some_and(|m| m.shared),
        "raw threaded output is the shared build"
    );
    assert!(
        ft.features.iter().any(|f| f == "+atomics"),
        "threaded std rebuilt with atomics: {:?}",
        ft.features
    );
}

/// Serve one request of the fake WebDriver server below: returns what it read. Like chromedriver it keeps the
/// connection open after replying (the caller holds the stream) and writes `Content-Length:N` without a space.
fn fake_webdriver_reply(s: &mut TcpStream) -> (String, String, Value) {
    let Ok(clone) = s.try_clone() else {
        return (String::new(), String::new(), Value::Null);
    };
    let mut r = BufReader::new(clone);
    let mut line = String::new();
    let _ = r.read_line(&mut line);
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
    );
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; len];
    let _ = r.read_exact(&mut body);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if method == "POST" && path == "/session" {
        // Chunked, split inside the two-byte `é`: the client must join bytes before decoding text.
        let json =
            r#"{"value":{"sessionId":"s-1","capabilities":{"browserName":"safari","platformName":"mé"}}}"#
                .as_bytes();
        let cut = json
            .iter()
            .position(|&b| b == 0xC3)
            .map_or(json.len() / 2, |i| i + 1);
        let mut out =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec();
        for part in [&json[..cut], &json[cut..]] {
            out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            out.extend_from_slice(part);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        let _ = s.write_all(&out);
    } else {
        let reply = if path == "/status" {
            r#"{"value":{"ready":true,"message":""}}"#
        } else {
            r#"{"value":null}"#
        };
        let _ = s.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length:{}\r\n\r\n{reply}",
                reply.len()
            )
            .as_bytes(),
        );
    }
    (method, path, body)
}

/// The `webdriver` kind's client against a scripted server (no browser): readiness on `/status`, a new session
/// with the `alwaysMatch` capabilities (chunked reply), one navigation, and the session deleted on drop.
#[test]
fn webdriver_client_follows_the_session_protocol() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind: {e}"));
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or_else(|e| panic!("addr: {e}"));
    let (tx, rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut open = Vec::new();
        for mut s in listener.incoming().flatten() {
            let request = fake_webdriver_reply(&mut s);
            open.push(s);
            let last = request.0 == "DELETE";
            let _ = tx.send(request);
            if last {
                break;
            }
        }
        open.len()
    });
    let caps = serde_json::json!({ "browserName": "safari" });
    let session = WebDriverSession::open(port, None, caps.clone());
    assert_eq!(session.id, "s-1");
    session.navigate("http://127.0.0.1:9/index.html?seed=7");
    drop(session);
    assert_eq!(server.join().ok(), Some(4), "four kept-alive connections");
    let log: Vec<(String, String, Value)> = rx.try_iter().collect();
    let calls: Vec<(&str, &str)> = log.iter().map(|(m, p, _)| (m.as_str(), p.as_str())).collect();
    assert_eq!(
        calls,
        [
            ("GET", "/status"),
            ("POST", "/session"),
            ("POST", "/session/s-1/url"),
            ("DELETE", "/session/s-1"),
        ]
    );
    assert_eq!(
        log[1].2,
        serde_json::json!({ "capabilities": { "alwaysMatch": caps } })
    );
    assert_eq!(log[2].2["url"], "http://127.0.0.1:9/index.html?seed=7");
    let mut framed: &[u8] = b"3\r\nabc\r\n2;x=1\r\nde\r\n0\r\n\r\nNEXT";
    assert_eq!(read_chunked(&mut framed), Ok(b"abcde".to_vec()));
    assert_eq!(
        framed, b"NEXT",
        "stops after the trailer, leaving the next bytes unread"
    );
}
