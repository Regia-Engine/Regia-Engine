// SPDX-License-Identifier: MPL-2.0
//! Shared native Rust driver for the browser foundation and hello_window smoke fixtures.
//! Only explicitly named wasm/glue resources are served. No external HTTP dependency is needed.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const WATCHDOG: Duration = Duration::from_secs(180);

fn serve(
    mut stream: TcpStream,
    dist: &Path,
    module: &str,
    page: &[u8],
    result: &mpsc::Sender<String>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(WATCHDOG))?;
    stream.set_write_timeout(Some(WATCHDOG))?;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
        if bytes.len() > 16_384 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]);
    let target = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .to_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    if length > 4096 {
        return Ok(());
    }
    while bytes.len() < header_end + length {
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
    if target == "/fetch-redirect.bin" {
        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /fetch-data.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    }
    let (status, kind, body) = if matches!(target.as_str(), "/" | "/index.html") {
        ("200 OK", "text/html", page.to_vec())
    } else if target == format!("/{module}.js") {
        (
            "200 OK",
            "text/javascript",
            std::fs::read(dist.join(format!("{module}.js")))?,
        )
    } else if target == format!("/{module}_bg.wasm") {
        (
            "200 OK",
            "application/wasm",
            std::fs::read(dist.join(format!("{module}_bg.wasm")))?,
        )
    } else if target == "/result" {
        let body = String::from_utf8_lossy(&bytes[header_end..header_end + length]).into_owned();
        let _ = result.send(body);
        ("200 OK", "text/plain", b"received".to_vec())
    } else if target == "/fetch-data.bin" {
        (
            "200 OK",
            "application/octet-stream",
            b"Regia browser fetch".to_vec(),
        )
    } else {
        ("404 Not Found", "text/plain", Vec::new())
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}

/// Serves one fixture, runs a private Chrome instance and returns its posted result.
/// `profile` must be an existing unique test directory. `module` is an ASCII identifier.
/// A watchdog prevents an unresponsive browser hanging tests; it is not a performance budget.
pub fn run(
    chrome: &Path,
    dist: PathBuf,
    module: &str,
    page: &[u8],
    query: &str,
    extra_args: &[&str],
    profile: &Path,
) -> Result<String, String> {
    if module.is_empty() || !module.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("invalid test module name".into());
    }
    for file in [format!("{module}.js"), format!("{module}_bg.wasm")] {
        if !dist.join(&file).is_file() {
            return Err(format!("missing fixture {file}"));
        }
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let (send, receive) = mpsc::channel();
    let module = module.to_owned();
    let page = page.to_vec();
    let server = std::thread::Builder::new()
        .name("regia-browser-http".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(stream) = stream {
                    let _ = serve(stream, &dist, &module, &page, &send);
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let stderr_path = profile.join("browser.stderr.log");
    let stderr = std::fs::File::create(&stderr_path);
    let child = match stderr {
        Ok(stderr) => Command::new(chrome)
            .args([
                "--headless",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--no-first-run",
                "--no-default-browser-check",
                "--enable-logging=stderr",
            ])
            .args(extra_args)
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("http://{address}/?{query}"))
            .env_remove("VK_ICD_FILENAMES")
            .env_remove("VK_LOADER_DRIVERS_SELECT")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn(),
        Err(error) => Err(error),
    };
    let result = match child {
        Ok(mut child) => {
            let result = receive.recv_timeout(WATCHDOG).map_err(|e| e.to_string());
            let _ = child.kill();
            let _ = child.wait();
            result
        }
        Err(error) => Err(error.to_string()),
    };
    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(address);
    server
        .join()
        .map_err(|_| "browser HTTP server panicked".to_owned())?;
    result.map_err(|error| {
        let stderr = std::fs::read_to_string(stderr_path).unwrap_or_default();
        format!(
            "{error}; browser stderr: {}",
            stderr.chars().take(4000).collect::<String>()
        )
    })
}
