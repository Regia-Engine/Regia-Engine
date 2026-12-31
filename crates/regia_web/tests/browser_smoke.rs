// SPDX-License-Identifier: MPL-2.0
//! The web player in a real headless browser: WebGPU, WebGL2 and no graphics at all.
//!
//! Needs a wasm build and a browser, so it reports a skip without them:
//! - `REGIA_WEB_DIST`: the `wasm-bindgen --target web` output folder (`cargo xtask web-player` writes one).
//! - `REGIA_HEADLESS_CHROME`: a headless Chromium binary, else the newest one under `~/.cache/ms-playwright`.
//! - `REGIA_JW_REQUIRE_BROWSER=1`: a missing piece fails instead of skipping.
//! - `REGIA_WEB_EVIDENCE`: a folder for the screenshots the page takes.
//!
//! Software rendering only (SwiftShader), so no GPU is touched. The browser runs under a watchdog, not a
//! budget: a slow machine passes. The browser never inherits a Vulkan driver override: with the build machines' lavapipe
//! one it picks that driver for WebGPU instead of SwiftShader, and canvas readback comes back blank.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use regia_viewer_pack::cook::{self, CookOptions};
use regia_viewer_pack::standin;
use serde_json::Value;

#[path = "common/cdp.rs"]
mod cdp;

const SMOKE_PAGE: &str = include_str!("smoke.html");
/// The demo page `regia viewer standin --pack` writes; the test proves it really drives this player.
const DEMO_PAGE: &str = include_str!("../../regia_viewer_pack/web/demo/index.html");
/// Added to the demo page under test: waits for the player, taps a value, reports what the page shows.
const DEMO_PROBE: &str = r##"<script type="module">
const report = async (results) => { await fetch("/result", { method: "POST", body: JSON.stringify(results) }); };
const r = [];
const check = (name, ok, detail) => r.push({ name, ok: !!ok, detail: String(detail) });
const status = document.getElementById("status");
for (let i = 0; i < 1200 && !status.textContent.startsWith("Drag to turn"); i++) await new Promise((d) => setTimeout(d, 100));
check("demo_says_ready", status.textContent.startsWith("Drag to turn"), status.textContent);
const buttons = [...document.querySelectorAll("#groups button")];
check("demo_lists_options", buttons.length >= 4, buttons.length);
const before = document.getElementById("build").textContent;
const next = buttons.find((b) => b.textContent === "14K Rose Gold");
if (next) next.click();
const after = document.getElementById("build").textContent;
check("demo_pick_changes_the_build", after !== before && after.includes("14K Rose Gold"), after.length);
const canvas = document.getElementById("view");
check("demo_canvas_is_sized", canvas.width > 1 && canvas.height > 1, canvas.width + "x" + canvas.height);
await report(r);
</script>"##;
const WATCHDOG: Duration = Duration::from_secs(600);

// Share the canonical helper without importing the full native engine into the lean wasm harness.
#[path = "../../regia_test_utils/src/temp.rs"]
pub mod regia_test_utils;

fn temp_dir(tag: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(tag)
}

fn find_chrome() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("REGIA_HEADLESS_CHROME") {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var("HOME").ok()?;
    let cache = Path::new(&home).join(".cache/ms-playwright");
    let mut found: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(cache).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("chromium_headless_shell-") {
            continue;
        }
        for sub in std::fs::read_dir(entry.path()).ok()?.flatten() {
            for binary in ["headless_shell", "chrome-headless-shell"] {
                let p = sub.path().join(binary);
                if p.is_file() {
                    found.push(p);
                }
            }
        }
    }
    found.sort();
    found.pop()
}

struct Site {
    dist: PathBuf,
    packages: PathBuf,
    damaged: PathBuf,
    evidence: Option<PathBuf>,
    result: Mutex<Option<mpsc::Sender<String>>>,
    requests: Mutex<BTreeMap<String, usize>>,
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn kind_of(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("js") => "text/javascript",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("png") => "image/png",
        Some("html") => "text/html",
        _ => "application/octet-stream",
    }
}

fn serve_file(stream: &mut TcpStream, root: &Path, rel: &str) {
    let safe = !rel.split('/').any(|p| p == ".." || p.is_empty());
    match std::fs::read(root.join(rel)) {
        Ok(body) if safe => respond(stream, "200 OK", kind_of(rel), &body),
        _ => respond(stream, "404 Not Found", "text/plain", b"not found"),
    }
}

fn handle(mut stream: TcpStream, site: &Site) {
    let mut data = Vec::new();
    let mut buffer = [0u8; 65536];
    let mut header_end = None;
    let mut want = 0usize;
    loop {
        if let Some(end) = header_end
            && data.len() >= end + want
        {
            break;
        }
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&buffer[..n]),
        }
        if header_end.is_none()
            && let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(p + 4);
            let head = String::from_utf8_lossy(&data[..p]).to_ascii_lowercase();
            want = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap_or(0);
        }
    }
    let Some(end) = header_end else {
        return;
    };
    let head = String::from_utf8_lossy(&data[..end]).to_string();
    let body = &data[end..];
    let mut words = head.split_whitespace();
    let method = words.next().unwrap_or("");
    let target = words.next().unwrap_or("").split('?').next().unwrap_or("");
    if method == "GET" {
        *site
            .requests
            .lock()
            .expect("request counters")
            .entry(target.to_owned())
            .or_default() += 1;
    }
    match (method, target) {
        ("GET", t) if t.starts_with("/pwa/") => {
            let rel = &t["/pwa/".len()..];
            serve_file(
                &mut stream,
                &site.packages.parent().expect("site root").join("pwa"),
                if rel.is_empty() { "index.html" } else { rel },
            );
        }
        ("GET", "/smoke.html") => respond(&mut stream, "200 OK", "text/html", SMOKE_PAGE.as_bytes()),
        ("GET", "/demo/index.html") => {
            let page = DEMO_PAGE.replace("</body>", &format!("{DEMO_PROBE}</body>"));
            respond(&mut stream, "200 OK", "text/html", page.as_bytes());
        }
        ("GET", t) if t.starts_with("/demo/pkg/") => {
            serve_file(&mut stream, &site.dist, &t["/demo/pkg/".len()..])
        }
        ("GET", "/studio-good/env.renv") => {
            let body = regia_viewer::BakedEnv::studio_default().to_bytes();
            respond(&mut stream, "200 OK", "application/octet-stream", &body);
        }
        ("GET", "/studio-bad/env.renv") => {
            respond(&mut stream, "200 OK", "application/octet-stream", b"not a studio")
        }
        ("POST", "/result") => {
            if let Some(sender) = site.result.lock().ok().and_then(|g| g.clone()) {
                let _ = sender.send(String::from_utf8_lossy(body).to_string());
            }
            respond(&mut stream, "200 OK", "text/plain", b"ok");
        }
        ("POST", t) if t.starts_with("/evidence/") => {
            if let Some(dir) = &site.evidence {
                save_data_url(&dir.join(&t["/evidence/".len()..]), body);
            }
            respond(&mut stream, "200 OK", "text/plain", b"ok");
        }
        ("GET", t) if t.starts_with("/dist/") => serve_file(&mut stream, &site.dist, &t["/dist/".len()..]),
        ("GET", t) if t.starts_with("/packages/") => {
            serve_file(&mut stream, &site.packages, &t["/packages/".len()..])
        }
        ("GET", t) if t.starts_with("/packages-damaged/") => {
            serve_file(&mut stream, &site.damaged, &t["/packages-damaged/".len()..]);
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

/// Decodes a `data:image/png;base64,` body to a file.
fn save_data_url(path: &Path, body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    let Some(b64) = text.split(',').nth(1) else {
        return;
    };
    let mut out = Vec::with_capacity(b64.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0);
    for c in b64.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        bits = (bits << 6) | u32::from(v);
        count += 1;
        if count == 4 {
            out.extend_from_slice(&[(bits >> 16) as u8, (bits >> 8) as u8, bits as u8]);
            bits = 0;
            count = 0;
        }
    }
    if count == 3 {
        out.extend_from_slice(&[(bits >> 10) as u8, (bits >> 2) as u8]);
    } else if count == 2 {
        out.push((bits >> 4) as u8);
    }
    let _ = std::fs::write(path, out);
}

fn start_site(site: Arc<Site>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let site = site.clone();
            std::thread::spawn(move || handle(stream, &site));
        }
    });
    port
}

fn run_browser(chrome: &Path, site: &Arc<Site>, port: u16, query: &str, flags: &[&str]) -> Vec<Value> {
    let profile = temp_dir("profile");
    let mut command = Command::new(chrome);
    command
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--mute-audio",
            "--window-size=400,400",
        ])
        .arg(format!("--user-data-dir={}", profile.display()))
        .env_remove("VK_ICD_FILENAMES")
        .env_remove("VK_DRIVER_FILES")
        .env_remove("VK_LOADER_DRIVERS_SELECT")
        .args(flags)
        .arg(format!("http://127.0.0.1:{port}/{query}"));
    run_page(command, site, &profile, query)
}

/// Starts `command` (a browser opening one page of the site), waits for the page's result under the watchdog,
/// then ends the browser and removes its profile.
fn run_page(mut command: Command, site: &Arc<Site>, profile: &Path, query: &str) -> Vec<Value> {
    let (sender, receiver) = mpsc::channel();
    *site.result.lock().expect("lock") = Some(sender);
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the browser starts");
    let stderr = child.stderr.take();
    let log = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    });
    let got = receiver.recv_timeout(WATCHDOG);
    let _ = child.kill();
    let _ = child.wait();
    let log = log.join().unwrap_or_default();
    let _ = std::fs::remove_dir_all(profile);
    let text = got.unwrap_or_else(|_| panic!("{query}: no result within the watchdog\n{log}"));
    serde_json::from_str::<Vec<Value>>(&text).unwrap_or_else(|e| panic!("{query}: {e}: {text}"))
}

fn assert_all(query: &str, results: &[Value]) {
    let mut failed = Vec::new();
    let mut names = BTreeMap::new();
    for r in results {
        let name = r["name"].as_str().unwrap_or("?").to_string();
        let ok = r["ok"].as_bool().unwrap_or(false);
        println!(
            "{query}: {name}: {} {}",
            if ok { "ok" } else { "FAILED" },
            r["detail"].as_str().unwrap_or("")
        );
        if !ok {
            failed.push(name.clone());
        }
        names.insert(name, ok);
    }
    assert!(!results.is_empty(), "{query}: the page reported nothing");
    assert!(failed.is_empty(), "{query}: failed checks: {failed:?}");
}

/// The cooked stand-ins and a damaged copy behind a local site. Returns the site, its port, the marquise
/// product's name and the folder to remove afterwards.
fn stand_up_site(dist: PathBuf) -> (Arc<Site>, u16, String, PathBuf) {
    let root = temp_dir("smoke");
    let set = standin::write(&root.join("in")).expect("stand-ins");
    let packages = root.join("packages");
    let mut product = None;
    for (recipe, graph) in set.recipes.iter().zip(&set.option_graphs) {
        let name = recipe
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("x")
            .to_string();
        let options = CookOptions {
            option_graph: Some(graph.clone()),
            materials: Some(set.library.clone()),
            ..CookOptions::default()
        };
        cook::pack(&set.kit_dir, recipe, &packages.join(&name), &options).expect("cooks");
        if name.contains("marquise") {
            product = Some(name);
        }
    }
    let product = product.expect("the marquise stand-in");

    // A copy of the package with one flipped byte.
    let damaged = root.join("damaged");
    std::fs::create_dir_all(&damaged).expect("dir");
    for entry in std::fs::read_dir(packages.join(&product))
        .expect("package")
        .flatten()
    {
        if entry.path().is_file() {
            std::fs::copy(entry.path(), damaged.join(entry.file_name())).expect("copy");
        }
    }
    let mesh = damaged.join("mesh.rvm");
    let mut bytes = std::fs::read(&mesh).expect("mesh");
    bytes[12] ^= 0x40;
    std::fs::write(&mesh, bytes).expect("write");

    let evidence = std::env::var("REGIA_WEB_EVIDENCE").ok().map(PathBuf::from);
    if let Some(dir) = &evidence {
        std::fs::create_dir_all(dir).expect("evidence dir");
    }
    let site = Arc::new(Site {
        dist,
        packages,
        damaged,
        evidence,
        result: Mutex::new(None),
        requests: Mutex::new(BTreeMap::new()),
    });
    let port = start_site(site.clone());
    (site, port, product, root)
}

#[test]
fn the_player_runs_in_a_browser() {
    let required = std::env::var("REGIA_JW_REQUIRE_BROWSER").as_deref() == Ok("1");
    let dist = std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from);
    let chrome = find_chrome();
    let (Some(dist), Some(chrome)) = (dist, chrome) else {
        assert!(
            !required,
            "REGIA_JW_REQUIRE_BROWSER=1, but REGIA_WEB_DIST or a headless browser is missing"
        );
        println!(
            "skipped: set REGIA_WEB_DIST (and a browser in REGIA_HEADLESS_CHROME or ~/.cache/ms-playwright)"
        );
        return;
    };
    let module = std::fs::metadata(dist.join("regia_web_bg.wasm")).map_or(0, |m| m.len());
    println!("module under test: {} ({module} bytes)", dist.display());
    let (site, port, product, root) = stand_up_site(dist);

    const SOFT_GL: &[&str] = &[
        "--use-gl=angle",
        "--use-angle=swiftshader",
        "--enable-unsafe-swiftshader",
        "--ignore-gpu-blocklist",
    ];
    const SOFT_WEBGPU: &[&str] = &[
        "--use-gl=angle",
        "--use-angle=swiftshader",
        "--enable-unsafe-swiftshader",
        "--enable-unsafe-webgpu",
        "--use-webgpu-adapter=swiftshader",
        "--enable-features=Vulkan,WebGPU",
        "--ignore-gpu-blocklist",
    ];
    // A 2x screen: pointers and the drawing size run on device pixels, tap distances stay in CSS pixels.
    const DENSE_GL: &[&str] = &[
        "--use-gl=angle",
        "--use-angle=swiftshader",
        "--enable-unsafe-swiftshader",
        "--ignore-gpu-blocklist",
        "--force-device-scale-factor=2",
    ];
    const NOTHING: &[&str] = &[
        "--disable-gpu",
        "--disable-software-rasterizer",
        "--disable-webgl",
        "--disable-webgl2",
        "--disable-features=WebGPU",
    ];

    let p = format!("product=/packages/{product}/");
    let mut failures = Vec::new();
    for (query, flags) in [
        // `perf=1` keeps the phone test's measuring code running; the numbers mean nothing on software rendering.
        (format!("backend=webgl2&perf=1&{p}"), SOFT_GL),
        (format!("backend=auto&expect=webgl2&{p}"), SOFT_GL),
        (format!("backend=webgl2&dense=1&{p}"), DENSE_GL),
        (format!("backend=webgpu&{p}"), SOFT_WEBGPU),
        (format!("backend=auto&expect=webgpu&{p}"), SOFT_WEBGPU),
        (format!("backend=auto&expect=none&{p}"), NOTHING),
    ] {
        let results = run_browser(&chrome, &site, port, &format!("smoke.html?{query}"), flags);
        if let Err(e) = std::panic::catch_unwind(|| assert_all(&query, &results)) {
            failures.push((query, e.downcast_ref::<String>().cloned().unwrap_or_default()));
        }
    }
    let demo = format!("demo/index.html?product=/packages/{product}/");
    let results = run_browser(&chrome, &site, port, &demo, SOFT_GL);
    if let Err(e) = std::panic::catch_unwind(|| assert_all(&demo, &results)) {
        failures.push((demo, e.downcast_ref::<String>().cloned().unwrap_or_default()));
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Preferences every Firefox run gets: no first-run pages, no updates or reports, software WebGL allowed.
const FIREFOX_BASE: &[(&str, &str)] = &[
    ("browser.shell.checkDefaultBrowser", "false"),
    ("browser.aboutwelcome.enabled", "false"),
    ("browser.startup.homepage_override.mstone", "\"ignore\""),
    ("datareporting.policy.dataSubmissionEnabled", "false"),
    ("toolkit.telemetry.reportingpolicy.firstRun", "false"),
    ("app.update.disabledForTesting", "true"),
    ("browser.tabs.remote.autostart", "true"),
    ("webgl.force-enabled", "true"),
    ("media.autoplay.default", "0"),
];

/// A private X display (`Xvfb -displayfd`), ended on drop. Headless Firefox finds no GL driver for WebGL; on a
/// virtual display it uses Mesa's software one.
struct VirtualDisplay {
    child: std::process::Child,
    display: String,
}

impl VirtualDisplay {
    fn start() -> Option<Self> {
        let mut child = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1024x768x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut out = child.stdout.take()?;
        let mut number = String::new();
        let mut byte = [0u8; 1];
        while out.read(&mut byte).ok()? == 1 && byte[0] != b'\n' {
            number.push(char::from(byte[0]));
        }
        if number.trim().is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(Self {
            child,
            display: format!(":{}", number.trim()),
        })
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Mesa's EGL vendor file: with it the GL loader never offers a GPU vendor's driver.
const MESA_EGL_VENDOR: &str = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
/// The software Vulkan driver: Firefox's WebGPU gets it whatever the environment names.
const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";

/// Opens one page of the site in Firefox on `display` with `prefs` added to a fresh profile's `user.js`.
/// Software rendering only: Mesa's llvmpipe for WebGL, a software Vulkan driver for WebGPU.
fn run_firefox(
    firefox: &Path,
    display: &VirtualDisplay,
    site: &Arc<Site>,
    port: u16,
    query: &str,
    prefs: &[(&str, &str)],
) -> Vec<Value> {
    let profile = temp_dir("firefox");
    let mut lines = String::new();
    for (key, value) in FIREFOX_BASE.iter().chain(prefs) {
        lines.push_str(&format!("user_pref(\"{key}\", {value});\n"));
    }
    std::fs::write(profile.join("user.js"), lines).expect("user.js");
    let mut command = Command::new(firefox);
    command
        .args(["--no-remote", "--window-size=400,400", "--profile"])
        .arg(&profile)
        .env("DISPLAY", &display.display)
        .env_remove("WAYLAND_DISPLAY")
        .env("MOZ_ENABLE_WAYLAND", "0")
        .env("MOZ_CRASHREPORTER_DISABLE", "1")
        .env("LIBGL_ALWAYS_SOFTWARE", "1")
        .env("GALLIUM_DRIVER", "llvmpipe")
        .env("__GLX_VENDOR_LIBRARY_NAME", "mesa");
    if Path::new(MESA_EGL_VENDOR).is_file() {
        command.env("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL_VENDOR);
    }
    if Path::new(LAVAPIPE_ICD).is_file() {
        command
            .env("VK_ICD_FILENAMES", LAVAPIPE_ICD)
            .env("VK_DRIVER_FILES", LAVAPIPE_ICD);
    }
    command.arg(format!("http://127.0.0.1:{port}/{query}"));
    run_page(command, site, &profile, query)
}

/// The same page in Firefox (JW-M1 asks for a second browser family) on a private `Xvfb` display, software
/// rendering only: WebGL2 on llvmpipe, WebGPU on lavapipe, no graphics, a 2x screen and the demo page.
///
/// Needs `REGIA_WEB_DIST`, a Firefox binary in `REGIA_FIREFOX` and `Xvfb` on the `PATH`, so it reports a skip
/// without them; `REGIA_JW_REQUIRE_FIREFOX=1` turns a missing piece into a failure.
#[test]
fn the_player_runs_in_firefox() {
    let required = std::env::var("REGIA_JW_REQUIRE_FIREFOX").as_deref() == Ok("1");
    let dist = std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from);
    let firefox = std::env::var("REGIA_FIREFOX").ok().map(PathBuf::from);
    let (Some(dist), Some(firefox)) = (dist, firefox) else {
        assert!(
            !required,
            "REGIA_JW_REQUIRE_FIREFOX=1, but REGIA_WEB_DIST or REGIA_FIREFOX is missing"
        );
        println!("skipped: set REGIA_WEB_DIST and REGIA_FIREFOX");
        return;
    };
    let Some(display) = VirtualDisplay::start() else {
        assert!(!required, "REGIA_JW_REQUIRE_FIREFOX=1, but Xvfb did not start");
        println!("skipped: Xvfb did not start");
        return;
    };
    let (site, port, product, root) = stand_up_site(dist);
    const WEBGPU: &[(&str, &str)] = &[
        ("dom.webgpu.enabled", "true"),
        ("gfx.webgpu.ignore-blocklist", "true"),
    ];
    const DENSE: &[(&str, &str)] = &[("layout.css.devPixelsPerPx", "\"2.0\"")];
    const NOTHING: &[(&str, &str)] = &[
        ("webgl.force-enabled", "false"),
        ("webgl.disabled", "true"),
        ("dom.webgpu.enabled", "false"),
    ];
    let p = format!("product=/packages/{product}/&tag=firefox");
    let mut failures = Vec::new();
    for (query, prefs) in [
        (format!("backend=webgl2&perf=1&{p}"), &[][..]),
        (format!("backend=webgl2&dense=1&{p}"), DENSE),
        (format!("backend=webgpu&{p}"), WEBGPU),
        (format!("backend=auto&expect=webgpu&{p}"), WEBGPU),
        (format!("backend=auto&expect=none&{p}"), NOTHING),
    ] {
        let results = run_firefox(
            &firefox,
            &display,
            &site,
            port,
            &format!("smoke.html?{query}"),
            prefs,
        );
        if let Err(e) = std::panic::catch_unwind(|| assert_all(&format!("firefox {query}"), &results)) {
            failures.push((query, e.downcast_ref::<String>().cloned().unwrap_or_default()));
        }
    }
    let demo = format!("demo/index.html?product=/packages/{product}/");
    let results = run_firefox(&firefox, &display, &site, port, &demo, WEBGPU);
    if let Err(e) = std::panic::catch_unwind(|| assert_all(&format!("firefox {demo}"), &results)) {
        failures.push((demo, e.downcast_ref::<String>().cloned().unwrap_or_default()));
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(failures.is_empty(), "{failures:#?}");
}

fn adb(serial: &str, args: &[&str]) -> String {
    let output = Command::new("adb")
        .arg("-s")
        .arg(serial)
        .args(args)
        .output()
        .expect("adb runs");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The same page in a phone's Chrome, with real numbers (`docs/specs/42-product-viewer.md` § 10). Not part of a
/// normal run: it takes over the phone's screen.
///
/// ```sh
/// REGIA_WEB_DIST=<dist> REGIA_WEB_ADB_SERIAL=<serial> REGIA_WEB_BACKEND=webgl2 \
///   cargo test -p regia_web --test browser_smoke on_a_phone -- --ignored --nocapture
/// ```
#[test]
#[ignore = "needs a phone on adb, an unlocked screen and REGIA_WEB_DIST"]
fn on_a_phone() {
    let dist = PathBuf::from(std::env::var("REGIA_WEB_DIST").expect("REGIA_WEB_DIST"));
    let serial = std::env::var("REGIA_WEB_ADB_SERIAL").expect("REGIA_WEB_ADB_SERIAL");
    let backend = std::env::var("REGIA_WEB_BACKEND").unwrap_or_else(|_| "webgl2".to_string());
    let browser =
        std::env::var("REGIA_WEB_ANDROID_BROWSER").unwrap_or_else(|_| "com.android.chrome".to_string());
    let (site, port, product, root) = stand_up_site(dist);
    let (sender, receiver) = mpsc::channel();
    *site.result.lock().expect("lock") = Some(sender);

    adb(
        &serial,
        &["reverse", &format!("tcp:{port}"), &format!("tcp:{port}")],
    );
    adb(&serial, &["shell", "input", "keyevent", "KEYCODE_WAKEUP"]);
    let url =
        format!("http://127.0.0.1:{port}/smoke.html?backend={backend}&product=/packages/{product}/&perf=1");
    let started = adb(
        &serial,
        &[
            "shell",
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            &format!("'{url}'"),
            &browser,
        ],
    );
    println!("{started}");
    let got = receiver.recv_timeout(WATCHDOG);
    adb(&serial, &["shell", "input", "keyevent", "KEYCODE_HOME"]);
    adb(&serial, &["reverse", "--remove", &format!("tcp:{port}")]);
    let _ = std::fs::remove_dir_all(&root);
    let text = got.expect("the page reported back");
    let results: Vec<Value> = serde_json::from_str(&text).expect("JSON");
    assert_all(&format!("phone {backend}"), &results);
}

const PWA_READY: &str = r#"new Promise((resolve,reject)=>{
  const check=()=>{
    if(!['http:','https:'].includes(location.protocol))return reject(new Error('viewer navigation did not reach the static application'));
    if(window.regiaReady)return resolve(true);
    const error=document.querySelector('[data-regia-startup-error]');
    if(error)return reject(new Error(error.textContent));
    requestAnimationFrame(check);
  };check();
})"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PwaCase {
    Offline,
    Update,
    FailedInstall,
    BootstrapOom,
    BootstrapDamaged,
    DamagedCache,
    FallbackRetry,
    TooNew,
}

fn pwa_browser(case: PwaCase) {
    let required = std::env::var("REGIA_JW_REQUIRE_BROWSER").as_deref() == Ok("1");
    let (Some(dist), Some(chrome)) = (
        std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from),
        find_chrome(),
    ) else {
        assert!(!required, "PWA browser test needs REGIA_WEB_DIST and Chromium");
        println!("skipped: PWA browser test needs REGIA_WEB_DIST and Chromium");
        return;
    };
    let (site, port, product, root) = stand_up_site(dist.clone());
    let app = root.join("pwa");
    std::fs::create_dir_all(&app).expect("app");
    for entry in std::fs::read_dir(site.packages.join(&product))
        .expect("package")
        .flatten()
    {
        if entry.path().is_file() {
            std::fs::copy(entry.path(), app.join(entry.file_name())).expect("fixture copy");
        }
    }
    let player = if matches!(case, PwaCase::BootstrapOom | PwaCase::BootstrapDamaged) {
        let player = root.join("bootstrap-oom-player");
        std::fs::create_dir_all(&player).expect("fake player");
        std::fs::copy(dist.join("regia_web_bg.wasm"), player.join("regia_web_bg.wasm"))
            .expect("wasm fixture");
        if case == PwaCase::BootstrapOom {
            std::fs::write(
                player.join("regia_web.js"),
                b"export default async function(){new WebAssembly.Memory({initial:1,maximum:1}).grow(1);}",
            )
            .expect("memory.grow refusal fixture");
        } else {
            std::fs::copy(dist.join("regia_web.js"), player.join("regia_web.js")).expect("glue fixture");
            std::fs::write(player.join("regia_web_bg.wasm"), b"damaged wasm")
                .expect("damaged module fixture");
        }
        player
    } else {
        dist.clone()
    };
    let studio = if case == PwaCase::Offline {
        let studio = root.join("offline-studio");
        std::fs::create_dir_all(&studio).expect("studio fixture");
        std::fs::write(
            studio.join("env.renv"),
            regia_viewer::BakedEnv::studio_default().to_bytes(),
        )
        .expect("studio environment");
        Some(studio)
    } else {
        None
    };
    regia_viewer_pack::pwa::write(&app, &player, studio.as_deref()).expect("PWA output");
    if case == PwaCase::FailedInstall {
        std::fs::remove_file(app.join("icon-512.png")).expect("broken cache install");
    }
    if case == PwaCase::TooNew {
        // A package cooked by a newer build: the shell installs, then the player refuses to open it.
        let path = app.join("manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("manifest")).expect("manifest JSON");
        manifest["format_version"] = serde_json::json!(99);
        std::fs::write(&path, serde_json::to_vec(&manifest).expect("manifest bytes"))
            .expect("too-new manifest");
    }
    let mut browser = cdp::Chrome::launch(&chrome);
    browser.call(
        "Network.setCacheDisabled",
        serde_json::json!({"cacheDisabled":true}),
    );
    browser.call("Page.addScriptToEvaluateOnNewDocument",serde_json::json!({"source":"window.startupErrors=[];document.addEventListener('regia-error',e=>window.startupErrors.push(e.detail),true);"}));
    let entry = if case == PwaCase::FallbackRetry {
        "startup-error.html"
    } else {
        "index.html"
    };
    browser.navigate(&format!("http://127.0.0.1:{port}/pwa/{entry}"));
    if case == PwaCase::FallbackRetry {
        browser.events_clear_for_reload();
        browser.eval("document.querySelector('button').click();void 0");
        browser.loaded();
        assert_eq!(
            browser.eval(PWA_READY),
            true,
            "the standalone failure page returns to the viewer"
        );
        drop(browser);
        std::fs::remove_dir_all(root).expect("cleanup");
        return;
    }
    if matches!(
        case,
        PwaCase::FailedInstall | PwaCase::BootstrapOom | PwaCase::BootstrapDamaged | PwaCase::TooNew
    ) {
        let expected = match case {
            PwaCase::BootstrapOom => "out_of_memory",
            PwaCase::BootstrapDamaged => "package_damaged",
            PwaCase::TooNew => "package_version_unsupported",
            _ => "fetch_failed",
        };
        assert_eq!(browser.eval("new Promise(resolve=>{const check=()=>{const error=document.querySelector('[data-regia-startup-error]');if(error)resolve(error.dataset.regiaStartupError);else requestAnimationFrame(check);};check();})"),expected);
        let errors = browser.eval("window.startupErrors");
        assert_eq!(
            errors.as_array().expect("errors").len(),
            1,
            "bootstrap reports once"
        );
        assert_eq!(errors[0]["code"], expected);
        if case == PwaCase::TooNew {
            let english = |key: &str| {
                regia_viewer_pack::STARTUP_MESSAGES
                    .lines()
                    .find_map(|line| line.strip_prefix(key)?.strip_prefix(" = "))
                    .expect("English message")
                    .to_owned()
            };
            let banner = browser.eval("document.querySelector('[data-regia-startup-error] p').textContent");
            assert_eq!(banner, english("viewer-startup-package-version-unsupported"));
            assert_ne!(
                banner,
                english("viewer-startup-fetch-failed"),
                "not the download message"
            );
        }
        if case == PwaCase::FailedInstall {
            assert!(
                browser
                    .eval("caches.keys()")
                    .as_array()
                    .expect("cache names")
                    .is_empty(),
                "failed generation deleted"
            );
        }
        drop(browser);
        std::fs::remove_dir_all(root).expect("cleanup");
        return;
    }
    assert_eq!(browser.eval(PWA_READY), true, "first online visit ready");
    assert_eq!(browser.eval("(async()=>{await navigator.serviceWorker.ready;if(!navigator.serviceWorker.controller)await new Promise(r=>navigator.serviceWorker.addEventListener('controllerchange',r,{once:true}));return true;})()"), true);
    if case == PwaCase::DamagedCache {
        assert_eq!(browser.eval("(async()=>{const cache=await caches.open((await caches.keys())[0]);const key=(await cache.keys()).find(r=>new URL(r.url).pathname.endsWith('/recipe.json'));await cache.put(key,new Response('damaged',{headers:{'Content-Type':'application/json'}}));return true;})()"),true);
        browser.events_clear_for_reload();
        browser.call("Page.reload", serde_json::json!({}));
        browser.loaded();
        assert_eq!(browser.eval("new Promise(resolve=>{const check=()=>{const e=document.querySelector('[data-regia-startup-error]');if(e)resolve(e.dataset.regiaStartupError);else requestAnimationFrame(check);};check();})"),"package_damaged");
        let before = site
            .requests
            .lock()
            .expect("counts")
            .get("/pwa/recipe.json")
            .copied()
            .unwrap_or(0);
        browser.events_clear_for_reload();
        browser.eval("document.querySelector('[data-regia-startup-error] button').click();void 0");
        browser.loaded();
        assert_eq!(
            browser.eval(PWA_READY),
            true,
            "Retry repaired damaged cached bytes"
        );
        assert_eq!(
            site.requests
                .lock()
                .expect("counts")
                .get("/pwa/recipe.json")
                .copied()
                .unwrap_or(0)
                - before,
            1
        );
        drop(browser);
        std::fs::remove_dir_all(root).expect("cleanup");
        return;
    }
    if case == PwaCase::Update {
        let old = browser.eval("caches.keys()");
        let file = app.join("recipe.json");
        let mut bytes = std::fs::read(&file).expect("recipe");
        bytes.push(b'\n');
        // Repack identical semantic JSON with changed source bytes and a new package hash, without touching
        // the frozen format's shape. Publish each file atomically, the manifest last.
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, &bytes).expect("changed recipe");
        std::fs::rename(tmp, &file).expect("publish recipe");
        let mut manifest: Value =
            serde_json::from_slice(&std::fs::read(app.join("manifest.json")).expect("manifest"))
                .expect("JSON");
        let mut files = regia_viewer_pack::read_dir(&site.packages.join(&product))
            .expect("original")
            .manifest
            .files;
        let entry = files
            .iter_mut()
            .find(|file| file.path == "recipe.json")
            .expect("recipe entry");
        entry.bytes = bytes.len() as u64;
        entry.blake3 = regia_viewer_pack::blake3_hex(&bytes);
        manifest["files"] = serde_json::to_value(&files).expect("files");
        manifest["package_hash"] = serde_json::json!(regia_viewer_pack::package_hash(&files));
        let tmp = app.join("manifest.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&manifest).expect("manifest JSON")).expect("write");
        std::fs::rename(tmp, app.join("manifest.json")).expect("publish manifest");
        let before = site
            .requests
            .lock()
            .expect("counts")
            .get("/pwa/recipe.json")
            .copied()
            .unwrap_or(0);
        regia_viewer_pack::pwa::write(&app, &dist, None).expect("repack PWA");
        // The shell reloads when the new worker controls it. Wait for a concrete browser load event.
        browser.call("Runtime.evaluate", serde_json::json!({"expression":"navigator.serviceWorker.getRegistration().then(r=>r.update());void 0"}));
        browser.loaded();
        assert_eq!(browser.eval(PWA_READY), true, "updated viewer ready");
        let new = browser.eval("caches.keys()");
        assert_ne!(old, new, "new hash installed");
        assert_eq!(
            new.as_array().expect("caches").len(),
            1,
            "old scope cache deleted"
        );
        assert_eq!(
            site.requests
                .lock()
                .expect("counts")
                .get("/pwa/recipe.json")
                .copied()
                .unwrap_or(0)
                - before,
            1,
            "changed bytes fetched once"
        );
    } else {
        let before: BTreeMap<_, _> = site
            .requests
            .lock()
            .expect("counts")
            .iter()
            .filter(|(path, _)| path.starts_with("/pwa/"))
            .map(|(path, count)| (path.clone(), *count))
            .collect();
        browser.offline(true);
        browser.events_clear_for_reload();
        browser.call("Page.reload", serde_json::json!({}));
        browser.loaded();
        assert_eq!(browser.eval(PWA_READY), true, "offline return visit ready");
        assert_eq!(
            site.requests
                .lock()
                .expect("counts")
                .iter()
                .filter(|(path, _)| path.starts_with("/pwa/"))
                .map(|(path, count)| (path.clone(), *count))
                .collect::<BTreeMap<_, _>>(),
            before,
            "zero requests reached the network"
        );
    }
    drop(browser);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_pwa_offline_return_visit() {
    pwa_browser(PwaCase::Offline);
}

#[test]
fn viewer_pwa_new_hash_replaces() {
    pwa_browser(PwaCase::Update);
}

#[test]
fn viewer_oom_code() {
    let required = std::env::var("REGIA_JW_REQUIRE_BROWSER").as_deref() == Ok("1");
    let (Some(dist), Some(chrome)) = (
        std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from),
        find_chrome(),
    ) else {
        assert!(
            !required,
            "OOM browser test requires wasm built with --features test-hooks and Chromium"
        );
        return;
    };
    let (site, port, _, root) = stand_up_site(dist);
    let results = run_browser(&chrome, &site, port, "smoke.html?oom=1", &["--disable-gpu"]);
    assert_all("viewer_oom_code", &results);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A copy of the package at `from` with one more mesh, of no triangles: the package is sound and opens, and
/// the renderer refuses it.
fn write_refused_package(from: &Path, to: &Path) {
    let package = regia_viewer_pack::read_dir(from).expect("package");
    let mut meshes = package.meshes;
    meshes.push(regia_viewer_pack::MeshData {
        name: "part:empty".into(),
        material_slot: "body".into(),
        ..regia_viewer_pack::MeshData::default()
    });
    let mesh = regia_viewer_pack::mesh::encode(&meshes).expect("encode");
    let mut manifest = package.manifest;
    std::fs::create_dir_all(to).expect("dir");
    for file in &mut manifest.files {
        if file.path == regia_viewer_pack::MESH_FILE {
            file.bytes = mesh.len() as u64;
            file.blake3 = regia_viewer_pack::blake3_hex(&mesh);
            std::fs::write(to.join(&file.path), &mesh).expect("write");
        } else {
            let copy = to.join(&file.path);
            std::fs::create_dir_all(copy.parent().expect("parent")).expect("dir");
            std::fs::copy(from.join(&file.path), copy).expect("copy");
        }
    }
    manifest.doc["files"] = serde_json::to_value(&manifest.files).expect("files");
    manifest.doc["package_hash"] = regia_viewer_pack::package_hash(&manifest.files).into();
    std::fs::write(
        to.join(regia_viewer_pack::MANIFEST_FILE),
        regia_viewer_pack::canonical_json(&manifest.doc),
    )
    .expect("write");
}

/// Runs one `flow` of the smoke page with software WebGPU (what a flow checks is the same on every backend).
fn flow_browser(flow: &str) {
    let required = std::env::var("REGIA_JW_REQUIRE_BROWSER").as_deref() == Ok("1");
    let (Some(dist), Some(chrome)) = (
        std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from),
        find_chrome(),
    ) else {
        assert!(!required, "{flow}: requires browser and wasm build");
        return;
    };
    let (site, port, product, root) = stand_up_site(dist);
    write_refused_package(&site.packages.join(&product), &site.packages.join("refused"));
    let query = format!(
        "smoke.html?backend=webgpu&flow={flow}&product=/packages/{product}/&refused=/packages/refused/"
    );
    let flags = [
        "--use-gl=angle",
        "--use-angle=swiftshader",
        "--enable-unsafe-swiftshader",
        "--enable-unsafe-webgpu",
        "--use-webgpu-adapter=swiftshader",
        "--enable-features=Vulkan,WebGPU",
        "--ignore-gpu-blocklist",
    ];
    let results = run_browser(&chrome, &site, port, &query, &flags);
    assert_all(flow, &results);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// An open whose package fails to load after a later `open()` or `destroy()` says that it was replaced or
/// that the player is gone, not that its package is missing, and leaves the shown product without an overlay.
#[test]
fn viewer_late_open_failure_is_superseded_or_destroyed() {
    flow_browser("late_opens");
}

/// One failure is one `error` event, and a destroyed player sends none.
#[test]
fn viewer_failure_is_reported_once() {
    flow_browser("error_events");
}

/// A press whose release never came does not turn a later hover into a drag.
#[test]
fn viewer_lost_pointer_release_does_not_stick() {
    flow_browser("lost_releases");
}

fn overlay_browser(damaged: bool, disabled: bool, translated: bool) {
    let required = std::env::var("REGIA_JW_REQUIRE_BROWSER").as_deref() == Ok("1");
    let (Some(dist), Some(chrome)) = (
        std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from),
        find_chrome(),
    ) else {
        assert!(!required, "overlay test requires browser and wasm build");
        return;
    };
    let (site, port, _, root) = stand_up_site(dist);
    let (query, flags) = if damaged {
        (
            "smoke.html?backend=webgl2&damageOnly=1",
            vec![
                "--use-gl=angle",
                "--use-angle=swiftshader",
                "--enable-unsafe-swiftshader",
                "--ignore-gpu-blocklist",
            ],
        )
    } else {
        (
            if disabled {
                "smoke.html?backend=auto&expect=none&noOverlay=1"
            } else if translated {
                "smoke.html?backend=auto&expect=none&translated=1"
            } else {
                "smoke.html?backend=auto&expect=none"
            },
            vec![
                "--disable-gpu",
                "--disable-software-rasterizer",
                "--disable-webgl",
                "--disable-webgl2",
                "--disable-features=WebGPU",
            ],
        )
    };
    let results = run_browser(&chrome, &site, port, query, &flags);
    assert_all(query, &results);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_overlay_no_gpu() {
    overlay_browser(false, false, false);
}

#[test]
fn viewer_overlay_damaged_package() {
    overlay_browser(true, false, false);
}

#[test]
fn viewer_overlay_disabled_keeps_event() {
    overlay_browser(false, true, false);
}

#[test]
fn viewer_overlay_touch_retry() {
    let required = std::env::var("REGIA_JW_REQUIRE_BROWSER").as_deref() == Ok("1");
    let (Some(dist), Some(chrome)) = (
        std::env::var("REGIA_WEB_DIST").ok().map(PathBuf::from),
        find_chrome(),
    ) else {
        assert!(!required, "touch overlay test needs wasm and Chromium");
        return;
    };
    let (site, port, _, root) = stand_up_site(dist);
    let mut browser = cdp::Chrome::launch_with(
        &chrome,
        &[
            "--disable-gpu",
            "--disable-software-rasterizer",
            "--disable-webgl",
            "--disable-webgl2",
            "--disable-features=WebGPU",
        ],
    );
    browser.call(
        "Emulation.setTouchEmulationEnabled",
        serde_json::json!({"enabled":true}),
    );
    browser.navigate(&format!(
        "http://127.0.0.1:{port}/smoke.html?backend=auto&expect=none"
    ));
    let button=browser.eval(r#"new Promise(resolve=>{const check=()=>{const button=document.querySelector('[data-regia-startup-error] button');if(button){const r=button.getBoundingClientRect();resolve({x:r.x+r.width/2,y:r.y+r.height/2,width:r.width,height:r.height});}else requestAnimationFrame(check);};check();})"#);
    assert!(
        button["width"].as_f64().expect("width") >= 44.0
            && button["height"].as_f64().expect("height") >= 44.0
    );
    if let Some(dir) = &site.evidence {
        let screenshot = browser.call("Page.captureScreenshot", serde_json::json!({"format":"png"}));
        let url = format!(
            "data:image/png;base64,{}",
            screenshot["data"].as_str().expect("screenshot")
        );
        save_data_url(&dir.join("viewer-overlay-touch.png"), url.as_bytes());
    }
    let before = site
        .requests
        .lock()
        .expect("counts")
        .get("/smoke.html")
        .copied()
        .unwrap_or(0);
    browser.events_clear_for_reload();
    browser.call(
        "Input.dispatchTouchEvent",
        serde_json::json!({"type":"touchStart","touchPoints":[{"x":button["x"],"y":button["y"]}]}),
    );
    browser.call(
        "Input.dispatchTouchEvent",
        serde_json::json!({"type":"touchEnd","touchPoints":[]}),
    );
    browser.loaded();
    assert_eq!(
        site.requests
            .lock()
            .expect("counts")
            .get("/smoke.html")
            .copied()
            .unwrap_or(0),
        before + 1,
        "a real touch activates Retry and reloads"
    );
    drop(browser);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_overlay_translation_is_text() {
    overlay_browser(false, false, true);
}

#[test]
fn viewer_pwa_failed_install_shows_error() {
    pwa_browser(PwaCase::FailedInstall);
}

#[test]
fn viewer_bootstrap_memory_grow_failure_is_coded() {
    pwa_browser(PwaCase::BootstrapOom);
}

#[test]
fn viewer_pwa_retry_repairs_damaged_cache() {
    pwa_browser(PwaCase::DamagedCache);
}

#[test]
fn viewer_bootstrap_damaged_wasm_is_coded() {
    pwa_browser(PwaCase::BootstrapDamaged);
}

#[test]
fn viewer_fallback_retry_opens_the_viewer() {
    pwa_browser(PwaCase::FallbackRetry);
}

#[test]
fn viewer_pwa_too_new_package_is_coded() {
    pwa_browser(PwaCase::TooNew);
}
