// SPDX-License-Identifier: MPL-2.0
//! `web_package_boots_optimized_game` (spec 141 § 2, plan W02, ADR-11454): the real `regia package
//! --target web --profile shipping` on the hello_window browser fixture, with the real cargo,
//! wasm-bindgen, pinned wasm-opt and brotli. The published directory is served as built, with
//! the headers of its own generated recipe, and a private headless Chrome instantiates the
//! optimized `single/game.wasm` and ticks the fixture's 120 fixed frames on WebGL2 and WebGPU
//! (software adapters: not GPU or performance proof). A second run loads the generated
//! `index.html` itself and checks that the bootstrap reached the game entry.
//!
//! Needs `REGIA_HEADLESS_CHROME`, `REGIA_WASM_BINDGEN`, `REGIA_WASM_OPT` and `brotli` (or
//! `REGIA_BROTLI`). Without them the test reports "not run"; with
//! `REGIA_WEB_GAMES_REQUIRE_BROWSER=1` (the browser host lane) a missing piece fails it. Run the
//! test binary directly (not under `cargo test`) so the inner cargo build does not wait on the
//! outer one's target-directory lock.
#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use regia_cli::web_package as web;

/// Watchdog so an unresponsive browser cannot hang the suite; not a performance budget.
const WATCHDOG: Duration = Duration::from_secs(240);

const SMOKE_PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Regia package smoke</title>
<canvas id="game" width="320" height="240"></canvas>
<script type="module">
const p = new URLSearchParams(location.search);
try {
  const m = await import('./single/game.js');
  await m.default({ module_or_path: new URL('./single/game.wasm', import.meta.url) });
  await m.run_web_smoke(document.getElementById('game'), p.get('backend'), p.get('expected'), p.get('fallback') === 'true');
} catch (e) { await fetch('/result', { method: 'POST', body: 'failed:' + String(e) }); }
</script>
"#;

const CHROME_FLAGS: &[&str] = &[
    "--use-gl=angle",
    "--use-angle=swiftshader",
    "--enable-unsafe-swiftshader",
    "--enable-unsafe-webgpu",
    "--use-webgpu-adapter=swiftshader",
    "--enable-features=Vulkan,WebGPU",
    "--ignore-gpu-blocklist",
    "--autoplay-policy=no-user-gesture-required",
];

/// What the test server saw: request paths with the content type and encoding it answered.
type Served = Arc<Mutex<Vec<(String, String, String)>>>;

fn respond(
    stream: &mut TcpStream,
    status: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    )?;
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    stream.write_all(body)
}

fn serve(
    mut stream: TcpStream,
    root: &Path,
    rules: &[web::HeaderRule],
    result: &mpsc::Sender<String>,
    served: &Served,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(WATCHDOG))?;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        if bytes.len() > 32_768 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let header = |name: &str| {
        head.lines().find_map(|line| {
            let (n, v) = line.split_once(':')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
        })
    };
    let length: usize = header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .min(8192);
    while bytes.len() < header_end + length {
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
    let target = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_owned();
    let plain = |kind: &str| BTreeMap::from([("Content-Type".to_owned(), kind.to_owned())]);
    match target.as_str() {
        "/result" => {
            let end = (header_end + length).min(bytes.len());
            let _ = result.send(String::from_utf8_lossy(&bytes[header_end..end]).into_owned());
            return respond(&mut stream, "200 OK", &plain("text/plain"), b"received");
        }
        "/__smoke.html" => return respond(&mut stream, "200 OK", &plain("text/html"), SMOKE_PAGE.as_bytes()),
        // The fixture's own fetch probe (hello_window::verify_web_fetch), not package files.
        "/fetch-data.bin" => {
            return respond(
                &mut stream,
                "200 OK",
                &plain("application/octet-stream"),
                b"Regia browser fetch",
            );
        }
        "/fetch-redirect.bin" => {
            let headers = BTreeMap::from([("Location".to_owned(), "/fetch-data.bin".to_owned())]);
            return respond(&mut stream, "302 Found", &headers, b"");
        }
        _ => {}
    }
    let path = if target == "/" {
        "/index.html".to_owned()
    } else {
        target
    };
    let relative = Path::new(path.trim_start_matches('/'));
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return respond(&mut stream, "404 Not Found", &plain("text/plain"), b"");
    }
    let gzip_ok = header("accept-encoding").is_some_and(|v| v.contains("gzip"));
    let encoded = format!("{path}.gz");
    let (served_path, file) = if gzip_ok && root.join(encoded.trim_start_matches('/')).is_file() {
        (encoded, root.join(format!("{}.gz", relative.display())))
    } else {
        (path.clone(), root.join(relative))
    };
    match std::fs::read(&file) {
        Ok(body) => {
            let headers = web::headers_for(rules, &served_path);
            if let Ok(mut log) = served.lock() {
                log.push((
                    path.clone(),
                    headers.get("content-type").cloned().unwrap_or_default(),
                    headers.get("content-encoding").cloned().unwrap_or_default(),
                ));
            }
            respond(&mut stream, "200 OK", &headers, &body)
        }
        Err(_) => respond(&mut stream, "404 Not Found", &plain("text/plain"), b""),
    }
}

struct Server {
    address: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    results: mpsc::Receiver<String>,
    served: Served,
}

impl Server {
    fn start(root: PathBuf, rules: Vec<web::HeaderRule>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (send, results) = mpsc::channel();
        let served: Served = Arc::default();
        let log = served.clone();
        let thread = std::thread::Builder::new()
            .name("regia-web-package-http".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        let _ = serve(stream, &root, &rules, &send, &log);
                    }
                }
            })?;
        Ok(Self {
            address,
            stop,
            thread: Some(thread),
            results,
            served,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn chrome(chrome: &Path, profile: &Path, extra: &[&str], url: &str) -> Command {
    let mut command = Command::new(chrome);
    command
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--no-default-browser-check",
        ])
        .args(CHROME_FLAGS)
        .args(extra)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(url)
        .env_remove("VK_ICD_FILENAMES")
        .env_remove("VK_LOADER_DRIVERS_SELECT");
    command
}

/// The tools and browser, or `None` (with the reason printed) when this host has none.
fn tools() -> Option<PathBuf> {
    let required = std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1");
    let missing: Vec<&str> = ["REGIA_HEADLESS_CHROME", "REGIA_WASM_BINDGEN", "REGIA_WASM_OPT"]
        .into_iter()
        .filter(|var| std::env::var_os(var).is_none())
        .collect();
    if missing.is_empty() {
        return std::env::var_os("REGIA_HEADLESS_CHROME").map(PathBuf::from);
    }
    assert!(
        !required,
        "REGIA_WEB_GAMES_REQUIRE_BROWSER=1 but {missing:?} unset"
    );
    eprintln!("web_package_boots_optimized_game not run: {missing:?} unset (browser host only)");
    None
}

/// Host-side check of a hello probe `ok:` report: 120 presents on `expected`, every frame either
/// presented or ran before the canvas's first layout (`frame_count == 120 + awaiting_layout`), and
/// no skipped present or suspended submit. The probe's 12 counters are followed by its pixel
/// result (`max_error=`) and any later suffix fields (the audio clock), which the probe checks.
fn probe_accounts_every_frame(result: &str, expected: &str) -> bool {
    let Some(detail) = result.strip_prefix("ok:") else {
        return false;
    };
    let values: Vec<&str> = detail.split(',').collect();
    let awaiting = values
        .get(11)
        .and_then(|value| value.strip_prefix("awaiting_layout="))
        .and_then(|value| value.parse::<u64>().ok());
    let frames = values.get(2).and_then(|value| value.parse::<u64>().ok());
    values.len() >= 13
        && values[12].starts_with("max_error=")
        && values[0] == expected
        && values[1] == "120"
        && values[7] == "0"
        && values[8] == "0"
        && awaiting
            .zip(frames)
            .is_some_and(|(awaiting, frames)| frames == 120 + awaiting)
}

#[test]
fn probe_accounting_needs_every_frame_presented_or_before_layout() {
    let ok = "ok:webgl2,120,122,153,231,157,255,0,0,first_present_ms=1.0,input=11111111111,awaiting_layout=2,max_error=0,audio_frames=28672,audio_rate=48000";
    assert!(probe_accounts_every_frame(ok, "webgl2"));
    assert!(!probe_accounts_every_frame(ok, "webgpu"), "backend must match");
    // The suffix after the pixel result is the probe's own business (it checks the audio clock).
    let without_audio = ok.replace(",audio_frames=28672,audio_rate=48000", "");
    assert!(probe_accounts_every_frame(&without_audio, "webgl2"));
    // An unaccounted frame, a skipped present, a suspended submit, too few presents, a missing
    // counter and a probe failure are all refused.
    for bad in [
        ok.replace(",awaiting_layout=2,", ",awaiting_layout=1,"),
        ok.replace(",255,0,0,", ",255,1,0,"),
        ok.replace(",255,0,0,", ",255,0,1,"),
        ok.replace("webgl2,120,122,", "webgl2,119,121,"),
        ok.replace(",awaiting_layout=2", ""),
        ok.replace("ok:", "failed:"),
    ] {
        assert!(!probe_accounts_every_frame(&bad, "webgl2"), "{bad}");
    }
}

#[test]
fn web_package_boots_optimized_game() -> Result<(), Box<dyn std::error::Error>> {
    let Some(chrome_path) = tools() else {
        return Ok(());
    };
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let work = regia_test_utils::TempDir::new("web-package-boot");
    let out = work.path().join("pkg");
    // The real CLI, shipping profile: web-release build, wasm-bindgen, pinned wasm-opt, brotli.
    let cli = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args([
            "package",
            "--target",
            "web",
            "--profile",
            "shipping",
            "--json",
            "--project",
        ])
        .arg(repo.join("samples/hello_window"))
        .arg("--out")
        .arg(&out)
        .stdin(Stdio::null())
        .output()?;
    let stdout = String::from_utf8_lossy(&cli.stdout);
    let stderr = String::from_utf8_lossy(&cli.stderr);
    assert!(cli.status.success(), "regia package failed:\n{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap_or("{}"))?;
    assert_eq!(json["ok"], true, "{stdout}");
    // The published package verifies against its manifest and was optimized with the pin.
    let manifest = web::parse_manifest(&std::fs::read_to_string(out.join(web::MANIFEST_FILE))?)?;
    let mut list = Vec::new();
    let mut pending = vec![out.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let rel = path.strip_prefix(&out)?.to_string_lossy().replace('\\', "/");
                list.push(rel);
            }
        }
    }
    let root = out.clone();
    web::verify_package(&manifest, &list, &|p| std::fs::read(root.join(p)))?;
    let web::Optimizer::Applied { version, .. } = &manifest.toolchain.optimizer else {
        panic!(
            "shipping package was not optimized: {:?}",
            manifest.toolchain.optimizer
        );
    };
    assert!(
        version.contains(&format!("version_{}", web::PINNED_WASM_OPT_VERSION)),
        "{version}"
    );
    let wasm = std::fs::read(out.join("single/game.wasm"))?;
    let summary = web::inspect_wasm(&wasm)?;
    assert_eq!(
        summary.memory_maximum_pages,
        Some(512 * web::MIB / web::WASM_PAGE)
    );
    assert!(
        !summary
            .custom_sections
            .iter()
            .any(|s| s == "name" || s.starts_with(".debug")),
        "{summary:?}"
    );
    assert!(
        manifest.budgets.measures.iter().all(|m| m.within_limit),
        "{:?}",
        manifest.budgets.measures
    );
    let report = std::fs::read_to_string(out.join("host/size-report.txt"))?;
    println!("{report}");
    // Serve the package as published, with its own header recipe.
    let rules = web::parse_headers_file(&std::fs::read_to_string(out.join("host/_headers"))?)?;
    let server = Server::start(out.clone(), rules)?;
    for (backend, expected) in [("webgl2", "webgl2"), ("webgpu", "webgpu")] {
        let profile = regia_test_utils::TempDir::new("web-package-chrome");
        let url = format!(
            "http://{}/__smoke.html?backend={backend}&expected={expected}&fallback=false",
            server.address
        );
        let mut child = chrome(&chrome_path, profile.path(), &[], &url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let result = server.results.recv_timeout(WATCHDOG);
        let _ = child.kill();
        let _ = child.wait();
        let result = result?;
        println!("{backend} (software adapter): {result}");
        assert!(
            probe_accounts_every_frame(&result, expected),
            "{backend}: {result}"
        );
    }
    let served = server.served.lock().map(|log| log.clone()).unwrap_or_default();
    let wasm_served = served
        .iter()
        .find(|(p, ..)| p == "/single/game.wasm")
        .ok_or("wasm never requested")?;
    assert_eq!(wasm_served.1, "application/wasm", "{served:?}");
    assert_eq!(
        wasm_served.2, "gzip",
        "the shipped .gz encoding was served: {served:?}"
    );
    // The generated bootstrap itself: after Chrome's virtual-time budget the status line is
    // hidden (instantiation done, start_web entered) and no start error is shown.
    let profile = regia_test_utils::TempDir::new("web-package-chrome-index");
    let dom = chrome(
        &chrome_path,
        profile.path(),
        &["--dump-dom", "--virtual-time-budget=15000"],
        &format!("http://{}/index.html", server.address),
    )
    .stderr(Stdio::null())
    .output()?;
    let dom = String::from_utf8_lossy(&dom.stdout);
    // Read the status paragraph itself: the inline bootstrap script also contains the
    // "Could not start" text, so a whole-document search can never pass.
    let status = dom
        .split_once("id=\"status\"")
        .and_then(|(_, rest)| rest.split_once("</p>"))
        .map(|(status, _)| status)
        .ok_or("bootstrap status line missing")?;
    assert!(
        status.starts_with(" hidden"),
        "bootstrap did not reach the game entry:\n{dom}"
    );
    assert!(!status.contains("Could not start"), "{dom}");
    Ok(())
}
