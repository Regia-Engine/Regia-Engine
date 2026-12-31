// SPDX-License-Identifier: MPL-2.0
//! `regia new` leaves a project that builds offline: it downloads the generated project's whole
//! dependency graph, which building the engine does not (the engine's own build never compiles the
//! template's build dependencies or another platform's crates).
//!
//! The tests serve a small registry on the loopback interface to a private `CARGO_HOME`, so
//! nothing here depends on the network or on what this machine has already downloaded.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_test_utils::unique_temp_dir;

/// The registry crates: what the quick template's build script needs, a dependency only the fake
/// engine has, and `naga`, which every generated project patches.
const CRATES: [(&str, &str, &[&str]); 5] = [
    ("winresource", "0.1.34", &[]),
    ("png", "0.18.1", &[]),
    ("toml", "1.0.0", &["std", "parse"]),
    ("engine-leaf", "1.0.0", &[]),
    ("naga", "30.0.1", &[]),
];

/// A `.crate` archive: a gzipped tar of a manifest and an empty library.
fn archive(name: &str, version: &str, features: &[&str]) -> Vec<u8> {
    let mut manifest =
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n\n[features]\n");
    for feature in features {
        manifest.push_str(&format!("{feature} = []\n"));
    }
    let mut tar = Vec::new();
    for (path, body) in [("Cargo.toml", manifest.as_str()), ("src/lib.rs", "")] {
        let mut header = [0_u8; 512];
        let mut put = |at: usize, text: &str| header[at..at + text.len()].copy_from_slice(text.as_bytes());
        put(0, &format!("{name}-{version}/{path}"));
        put(100, "0000644\0");
        put(108, "0000000\0");
        put(116, "0000000\0");
        put(124, &format!("{:011o}\0", body.len()));
        put(136, "00000000000\0");
        put(148, "        ");
        put(156, "0");
        put(257, "ustar\x0000");
        let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(body.as_bytes());
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).expect("gzip");
    gz.finish().expect("gzip")
}

/// A sparse registry on the loopback interface.
struct Registry {
    url: String,
    /// `.crate` downloads served.
    downloads: Arc<AtomicUsize>,
}

impl Registry {
    fn start(scratch: &Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let mut files = vec![(
            "/config.json".to_owned(),
            format!("{{\"dl\":\"{url}/dl\"}}").into_bytes(),
        )];
        for (name, version, features) in CRATES {
            let bytes = archive(name, version, features);
            let path = scratch.join(format!("{name}.crate"));
            std::fs::write(&path, &bytes).expect("archive");
            let sum = regia_pt::sha256_file_hex(&path).expect("checksum");
            let index = match name.len() {
                3 => format!("/3/{}/{name}", &name[..1]),
                _ => format!("/{}/{}/{name}", &name[..2], &name[2..4]),
            };
            let features: serde_json::Map<String, serde_json::Value> = features
                .iter()
                .map(|feature| ((*feature).to_owned(), serde_json::json!([])))
                .collect();
            let row = serde_json::json!({
                "name": name, "vers": version, "deps": [], "cksum": sum,
                "features": features, "yanked": false,
            });
            files.push((index, format!("{row}\n").into_bytes()));
            files.push((format!("/dl/{name}/{version}/download"), bytes));
        }
        let downloads = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&downloads);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                // A client that hangs up early is cargo's business, not the registry's.
                let _ = answer(stream, &files, &served);
            }
        });
        Self { url, downloads }
    }
}

/// Answers one request and closes the connection.
fn answer(stream: TcpStream, files: &[(String, Vec<u8>)], downloads: &AtomicUsize) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    let path = request.split(' ').nth(1).unwrap_or_default();
    let found = files.iter().find(|(name, _)| name == path);
    if found.is_some() && path.starts_with("/dl/") {
        downloads.fetch_add(1, Ordering::Relaxed);
    }
    let (status, body) = found.map_or(("404 Not Found", &[][..]), |(_, body)| ("200 OK", body));
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

/// One machine: an engine folder, a `CARGO_HOME` with nothing downloaded, and a registry.
struct Machine {
    top: PathBuf,
    registry: Registry,
}

impl Machine {
    fn new(label: &str) -> Self {
        let top = unique_temp_dir(label);
        let write = |path: &str, text: &str| {
            let path = top.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
            std::fs::write(path, text).expect("write");
        };
        write(
            "engine/crates/regia/Cargo.toml",
            "[package]\nname = \"regia\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nnaga = \"30\"\nengine-leaf = \"1\"\n",
        );
        write("engine/crates/regia/src/lib.rs", "");
        for krate in ["egui", "egui-wgpu", "naga", "wgpu-hal", "winit"] {
            write(
                &format!("engine/vendor/{krate}/Cargo.toml"),
                &format!("[package]\nname = \"{krate}\"\nversion = \"30.0.1\"\nedition = \"2024\"\n"),
            );
            write(&format!("engine/vendor/{krate}/src/lib.rs"), "");
        }
        let registry = Registry::start(&top);
        write(
            "cargo-home/config.toml",
            &format!(
                "[source.crates-io]\nreplace-with = \"local\"\n\n[source.local]\nregistry = \"sparse+{}/\"\n",
                registry.url
            ),
        );
        Self { top, registry }
    }

    /// `command` with this machine's cargo and nothing of the outer build's.
    fn run(&self, command: &mut Command, offline: bool) -> Output {
        command
            .env("CARGO_HOME", self.top.join("cargo-home"))
            .env("CARGO_NET_OFFLINE", if offline { "true" } else { "false" })
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET")
            .output()
            .expect("the program runs")
    }

    fn regia_new(&self, extra: &[&str], offline: bool) -> Output {
        let engine = format!("path:{}", self.top.join("engine").display());
        let mut command = Command::new(env!("CARGO_BIN_EXE_regia"));
        command
            .args(["new", "First Game", "--template", "quick", "--engine-source"])
            .arg(engine)
            .arg("--path")
            .arg(&self.top)
            .args(extra);
        self.run(&mut command, offline)
    }

    fn project(&self) -> PathBuf {
        self.top.join("first_game")
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.top);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// KIF-1709: after `regia new` on a machine whose cargo cache is empty, the project's graph resolves
/// with cargo offline, which is how `agent.build_game` runs by default.
#[test]
fn kib_project_generated_build_a_new_project_builds_offline() {
    let machine = Machine::new("kib-new-fetch");
    let made = machine.regia_new(&[], false);
    assert!(made.status.success(), "{}", text(&made.stderr));
    assert_eq!(
        text(&made.stdout).trim(),
        machine.project().display().to_string(),
        "stdout is the project root alone"
    );
    let offline = machine.run(
        Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned()))
            .args(["metadata", "--offline", "--locked", "--format-version", "1"])
            .current_dir(machine.project()),
        true,
    );
    assert!(
        offline.status.success(),
        "the new project does not resolve offline: {}",
        text(&offline.stderr)
    );
    assert_eq!(
        machine.registry.downloads.load(Ordering::Relaxed),
        4,
        "every registry crate but the patched naga"
    );
}

/// KIF-1709: without a network the project is still created, and the message says what to run
/// before the first offline build.
#[test]
fn kib_project_generated_build_a_new_project_without_a_network_says_how_to_fetch() {
    let machine = Machine::new("kib-new-offline");
    let made = machine.regia_new(&[], true);
    let stderr = text(&made.stderr);
    assert!(made.status.success(), "{stderr}");
    assert!(machine.project().join("Cargo.toml").is_file());
    assert!(stderr.contains("warning: "), "{stderr}");
    assert!(stderr.contains("cargo fetch"), "{stderr}");
    assert_eq!(machine.registry.downloads.load(Ordering::Relaxed), 0);
}

/// `--no-fetch` creates the project without running cargo.
#[test]
fn kib_project_generated_build_no_fetch_downloads_nothing() {
    let machine = Machine::new("kib-new-no-fetch");
    let made = machine.regia_new(&["--no-fetch"], false);
    assert!(made.status.success(), "{}", text(&made.stderr));
    assert!(!machine.project().join("Cargo.lock").exists());
    assert_eq!(machine.registry.downloads.load(Ordering::Relaxed), 0);
}
