// SPDX-License-Identifier: MPL-2.0
//! Local browser startup validation of a staged shipping package (ADR-11454).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regia_cli::web_package;

const PAGE: &str = r#"<!doctype html><html><meta charset="utf-8"><canvas id="game" width="320" height="240"></canvas>
<script type="module">
const report = (body) => fetch('/__regia_package_smoke_result', {
  method: 'POST', headers: { 'X-Regia-Package-Check': 'startup' }, body,
});
try {
  const game = await import('./single/game.js');
  await game.default({ module_or_path: new URL('./single/game.wasm', import.meta.url) });
  await game.start_web(document.getElementById('game'), 'auto', 1);
  await report('ready');
} catch (error) { await report('failed: ' + String(error)); }
</script></html>"#;

const PAGE_PATH: &str = "/__regia_package_smoke.html";
const RESULT_PATH: &str = "/__regia_package_smoke_result";
// IO/process watchdogs, not performance acceptance limits.
const WATCHDOG: Duration = Duration::from_secs(120);
type StartupResult = std::result::Result<(), String>;

fn relative_path(target: &str) -> Option<PathBuf> {
    let path = target.split('?').next()?.strip_prefix('/')?;
    if path.contains('\\') {
        return None;
    }
    let path = Path::new(path);
    (!path.as_os_str().is_empty() && path.components().all(|part| matches!(part, Component::Normal(_))))
        .then(|| path.to_path_buf())
}

fn response(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn serve(mut stream: TcpStream, root: &Path, results: &SyncSender<StartupResult>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    let header_end = loop {
        let length = stream.read(&mut buffer)?;
        if length == 0 {
            return Ok(());
        }
        request.extend_from_slice(&buffer[..length]);
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            if end > 16_384 {
                return response(
                    &mut stream,
                    "431 Request Header Fields Too Large",
                    "text/plain",
                    b"",
                );
            }
            break end + 4;
        }
        if request.len() > 16_384 {
            return response(
                &mut stream,
                "431 Request Header Fields Too Large",
                "text/plain",
                b"",
            );
        }
    };
    let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
    let header = |wanted: &str| {
        head.lines().skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted).then(|| value.trim())
        })
    };
    let mut fields = head.split_whitespace();
    let method = fields.next().unwrap_or("");
    let target = fields.next().unwrap_or("");
    if method == "POST" && target == RESULT_PATH {
        // A cross-origin page cannot send this header without an OPTIONS/CORS grant,
        // which this localhost-only server never provides.
        if header("x-regia-package-check") != Some("startup") {
            return response(&mut stream, "403 Forbidden", "text/plain", b"");
        }
        let length = header("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        if length > 8192 {
            let _ = results.try_send(Err("startup diagnostic exceeds 8192 bytes".to_owned()));
            return response(&mut stream, "413 Content Too Large", "text/plain", b"");
        }
        while request.len() < header_end + length {
            let read = stream.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let end = (header_end + length).min(request.len());
        let body = &request[header_end..end];
        let result = if end != header_end + length {
            Err("startup reply truncated".to_owned())
        } else if body == b"ready" {
            Ok(())
        } else if body.is_empty() {
            Err("startup reply did not report readiness".to_owned())
        } else {
            Err(String::from_utf8_lossy(body).into_owned())
        };
        let _ = results.try_send(result);
        return response(&mut stream, "200 OK", "text/plain", b"received");
    }
    if method != "GET" {
        return response(&mut stream, "405 Method Not Allowed", "text/plain", b"");
    }
    if target == PAGE_PATH {
        return response(&mut stream, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes());
    }
    let Some(path) = relative_path(target) else {
        return response(&mut stream, "404 Not Found", "text/plain", b"");
    };
    match std::fs::read(root.join(&path)) {
        Ok(body) => response(
            &mut stream,
            "200 OK",
            web_package::content_type(&path.to_string_lossy()),
            &body,
        ),
        Err(_) => response(&mut stream, "404 Not Found", "text/plain", b""),
    }
}

struct Server {
    address: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    results: Receiver<StartupResult>,
}

impl Server {
    fn start(root: &Path) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let root = root.to_path_buf();
        let (send, results) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("regia-package-smoke".to_owned())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::debug!(%error, "browser startup accept failed");
                            break;
                        }
                    };
                    if let Err(error) = serve(stream, &root, &send) {
                        tracing::debug!(%error, "browser startup request failed");
                    }
                }
            })?;
        Ok(Self {
            address,
            stop,
            thread: Some(thread),
            results,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("browser startup server panicked");
        }
    }
}

/// Instantiates and starts the staged entry in headless Chromium before publication.
/// The separate fixture acceptance proves fixed ticks and both rendering backends.
pub(super) fn check(stage: &Path, scratch: &Path) -> Result<String> {
    let browser = super::tool("REGIA_HEADLESS_CHROME", "chromium");
    check_with_browser(&browser, stage, scratch)
}

fn check_with_browser(browser: &std::ffi::OsStr, stage: &Path, scratch: &Path) -> Result<String> {
    let version = regia_core::program::command_at(browser)
        .arg("--version")
        .output()
        .context("web_browser_missing: provide Chromium via REGIA_HEADLESS_CHROME or chromium on PATH")?;
    if !version.status.success() {
        bail!("web_browser_missing: Chromium --version failed");
    }
    let version = super::first_line(&String::from_utf8_lossy(&version.stdout));
    if version.is_empty() {
        bail!("web_browser_missing: Chromium did not report its version");
    }
    let server = Server::start(stage).context("web_browser_failed: starting localhost validation server")?;
    let diagnostics = scratch.join("browser-startup.stderr");
    let log =
        std::fs::File::create(&diagnostics).context("web_browser_failed: creating browser diagnostic log")?;
    let mut child = regia_core::program::command_at(browser)
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--use-gl=angle",
            "--use-angle=swiftshader",
            "--enable-unsafe-swiftshader",
            "--enable-unsafe-webgpu",
            "--use-webgpu-adapter=swiftshader",
            "--enable-features=Vulkan,WebGPU",
            "--ignore-gpu-blocklist",
        ])
        .arg(format!(
            "--user-data-dir={}",
            scratch.join("browser-profile").display()
        ))
        .arg(format!("http://{}{PAGE_PATH}", server.address))
        .env_remove("VK_ICD_FILENAMES")
        .env_remove("VK_LOADER_DRIVERS_SELECT")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .context("web_browser_failed: starting Chromium")?;
    let result = server.results.recv_timeout(WATCHDOG);
    let _ = child.kill();
    child
        .wait()
        .context("web_browser_failed: waiting for Chromium shutdown")?;
    let failure = match result {
        Ok(Ok(())) => None,
        Ok(Err(message)) => Some(message),
        Err(error) => Some(format!("startup reply unavailable: {error}")),
    };
    if let Some(failure) = failure {
        let diagnostics = std::fs::read_to_string(diagnostics).unwrap_or_default();
        bail!("web_browser_failed: {failure}\n{diagnostics}");
    }
    Ok(format!(
        "browser: {version}\nentry startup: passed\nrenderer: software validation; no hardware/performance claim\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_browser_is_an_explicit_refusal() -> Result<()> {
        let root = regia_test_utils::TempDir::new("web-startup-missing-browser");
        let browser = root.path().join("missing-chromium");
        let error = check_with_browser(browser.as_os_str(), root.path(), root.path())
            .expect_err("required browser executable is missing");
        assert!(error.to_string().starts_with("web_browser_missing:"), "{error}");
        assert!(!root.path().join("browser-startup.stderr").exists());
        Ok(())
    }

    #[test]
    fn startup_reply_carries_success_and_entry_failure() -> Result<()> {
        let root = regia_test_utils::TempDir::new("web-startup-reply");
        for body in ["ready", "failed: invalid entry"] {
            let server = Server::start(root.path())?;
            let mut stream = TcpStream::connect(server.address)?;
            write!(
                stream,
                "POST {RESULT_PATH} HTTP/1.1\r\nHost: localhost\r\nX-Regia-Package-Check: startup\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
            let result = server.results.recv_timeout(WATCHDOG)?;
            assert_eq!(
                result,
                if body == "ready" {
                    Ok(())
                } else {
                    Err(body.to_owned())
                }
            );
            let mut reply = String::new();
            stream.read_to_string(&mut reply)?;
            assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        }
        Ok(())
    }

    #[test]
    fn startup_server_rejects_paths_outside_the_stage() {
        for target in [
            "",
            "relative.wasm",
            "/../secret",
            "/a/../../secret",
            "//secret",
            "/a\\..\\secret",
        ] {
            assert!(relative_path(target).is_none(), "{target}");
        }
        assert_eq!(
            relative_path("/single/game.wasm?cache=1"),
            Some(PathBuf::from("single/game.wasm"))
        );
    }
}
