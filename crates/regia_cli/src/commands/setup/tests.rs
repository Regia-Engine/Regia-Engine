// SPDX-License-Identifier: MPL-2.0
//! `regia setup` against a fake host (spec 125 § 12.4): plans per OS, consent enforcement, the
//! spawner's deny list, resumability, idempotence, the state file and checked downloads.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_render::gpu_select::HostAdapters;
use serde_json::Value;

use super::host::{CommandSpec, ExecOutput, Host, Purpose, refusal};
use super::state::SetupState;
use super::steps::{DISTRO_PACKAGES, Toolchain};
use super::*;

const ARCH_RELEASE: &str = "NAME=\"Arch Linux\"\nID=arch\n";
const UBUNTU_RELEASE: &str = "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n";
const FEDORA_RELEASE: &str = "NAME=\"Fedora Linux\"\nID=fedora\n";

/// A machine made of a temporary folder, an environment, a set of programs that answer, and a
/// record of every process `regia setup` asked it to start.
struct Fake {
    root: PathBuf,
    os: &'static str,
    env: BTreeMap<String, String>,
    os_release: Option<String>,
    free: Option<u64>,
    /// `"program arg ..."` → stdout of a probe that succeeds.
    tools: BTreeMap<String, String>,
    /// Command-line prefixes whose next action fails once.
    fail_once: RefCell<Vec<String>>,
    spawned: RefCell<Vec<CommandSpec>>,
    /// The stand-in launcher (v08-po-setup-warm-verify): `regia run` compiles the launcher unless
    /// `cargo build` with `regia run`'s own arguments built it; while it compiles, the game cannot
    /// answer. Its compile lasts this many `agent.hello` polls (counted, not timed).
    build_polls: usize,
    /// Polls a started, built game takes before it answers `agent.hello`.
    start_polls: usize,
    /// The launcher was built as `regia run` builds it.
    launcher_fresh: Cell<bool>,
    /// The background game: polls left before it answers (`None`: not running).
    game: Cell<Option<usize>>,
    /// The game exits on its own (a crash) at this `agent.hello` poll.
    game_exits_at: Option<usize>,
    /// The user interrupts setup at this `agent.hello` poll.
    interrupt_at: Option<usize>,
    hellos: Cell<usize>,
    /// The game's ready condition holds (`play.wait_until` answers `satisfied: true`).
    ready: bool,
    interrupted: Cell<bool>,
    /// No variable names a settings folder.
    no_config_dir: Cell<bool>,
    /// `wait_background` calls, and the background children they stopped.
    stops: Cell<usize>,
    stopped_running: Cell<usize>,
}

impl Fake {
    /// The settings folder of the machine; [`Host::config_dir`] answers it unless it is taken away.
    fn config_dir(&self) -> PathBuf {
        self.root.join("config/regia")
    }

    fn new(label: &str, os: &'static str) -> Self {
        let root = regia_test_utils::unique_temp_dir(&format!("setup_{label}"));
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let mut env = BTreeMap::new();
        let home_key = if os == "windows" { "USERPROFILE" } else { "HOME" };
        env.insert(home_key.to_string(), home.display().to_string());
        if os == "windows" {
            env.insert(
                "LOCALAPPDATA".into(),
                home.join("AppData").join("Local").display().to_string(),
            );
        }
        env.insert("DISPLAY".into(), ":0".into());
        Self {
            root,
            os,
            env,
            os_release: None,
            free: Some(10_000_000_000_000),
            tools: BTreeMap::new(),
            fail_once: RefCell::new(Vec::new()),
            spawned: RefCell::new(Vec::new()),
            build_polls: 0,
            start_polls: 0,
            launcher_fresh: Cell::new(false),
            game: Cell::new(None),
            game_exits_at: None,
            interrupt_at: None,
            hellos: Cell::new(0),
            no_config_dir: Cell::new(false),
            ready: true,
            interrupted: Cell::new(false),
            stops: Cell::new(0),
            stopped_running: Cell::new(0),
        }
    }

    /// Where cargo builds for a build in `cwd` on this fake: `CARGO_TARGET_DIR` as cargo reads it.
    fn cargo_target(&self, cwd: &Path) -> PathBuf {
        self.env
            .get("CARGO_TARGET_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map_or_else(
                || cwd.join("target"),
                |t| if t.is_absolute() { t } else { cwd.join(t) },
            )
    }

    /// Writes the launcher binary under the target folder of a build in `cwd`.
    fn write_launcher_bin(&self, cwd: &Path) -> std::io::Result<()> {
        let Ok(bin) = crate::commands::run::launcher_bin_name(cwd) else {
            return Ok(());
        };
        let debug = self.cargo_target(cwd).join("debug");
        std::fs::create_dir_all(&debug)?;
        std::fs::write(debug.join(format!("{bin}{}", std::env::consts::EXE_SUFFIX)), b"")
    }

    fn linux(label: &str, release: &str) -> Self {
        let mut f = Self::new(label, "linux");
        f.os_release = Some(release.to_string());
        f
    }

    fn tool(mut self, line: &str, stdout: &str) -> Self {
        self.tools.insert(line.to_string(), stdout.to_string());
        self
    }

    fn var(mut self, key: &str, value: &str) -> Self {
        self.env.insert(key.to_string(), value.to_string());
        self
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// A Linux machine with the compiler, the headers and a rustup with the pinned toolchain.
    fn ready_linux(label: &str) -> Self {
        let channel = Toolchain::builtin().channel;
        let targets = Toolchain::builtin().targets.join("\n");
        Self::linux(label, ARCH_RELEASE)
            .tool("cc --version", "cc 15")
            .tool(&format!("pkg-config {}", super::steps_pkg_config_line()), "")
            .tool("rustup --version", "rustup 1.28.2")
            .tool(
                "rustup toolchain list",
                &format!("{channel}-x86_64-unknown-linux-gnu (default)"),
            )
            .tool(
                &format!("rustup target list --installed --toolchain {channel}"),
                &targets,
            )
            .tool("cargo --version", "cargo 1.99.0")
    }

    /// An engine folder with built tools at the default answers' engine path.
    fn engine(&self) -> PathBuf {
        let dir = self.root.join("engine");
        std::fs::create_dir_all(dir.join("crates/regia")).expect("engine");
        std::fs::write(
            dir.join("crates/regia/Cargo.toml"),
            "[package]\nname = \"regia\"\n",
        )
        .expect("write");
        let bin = dir.join("target/release");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::write(bin.join("regia"), b"").expect("write");
        std::fs::write(bin.join("regia-editor"), b"").expect("write");
        dir
    }

    fn actions(&self) -> Vec<CommandSpec> {
        self.spawned
            .borrow()
            .iter()
            .filter(|c| c.purpose == Purpose::Action)
            .cloned()
            .collect()
    }

    fn count(&self, needle: &str) -> usize {
        self.spawned
            .borrow()
            .iter()
            .filter(|c| c.line().contains(needle))
            .count()
    }

    fn count_exact(&self, line: &str) -> usize {
        self.spawned.borrow().iter().filter(|c| c.line() == line).count()
    }

    fn arg_after(cmd: &CommandSpec, flag: &str) -> Option<String> {
        cmd.args
            .iter()
            .position(|a| a == flag)
            .and_then(|i| cmd.args.get(i + 1))
            .cloned()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Host for Fake {
    fn os(&self) -> &str {
        self.os
    }
    fn arch(&self) -> &str {
        "x86_64"
    }
    fn env(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned().filter(|v| !v.is_empty())
    }
    fn os_release(&self) -> Option<String> {
        self.os_release.clone()
    }
    fn free_bytes(&self, _path: &Path) -> Option<u64> {
        self.free
    }
    fn adapters(&self) -> HostAdapters {
        HostAdapters::default()
    }
    fn regia_exe(&self) -> PathBuf {
        self.root.join("tools/bin/regia")
    }
    fn config_dir(&self) -> Result<PathBuf, SetupError> {
        if self.no_config_dir.get() {
            return Err(regia_core::user_config::UserConfigError::Unresolved.into());
        }
        Ok(Fake::config_dir(self))
    }
    fn pause(&self, _seconds: u64) {}
    fn wait_background(&self, _timeout_s: u64) {
        self.stops.set(self.stops.get() + 1);
        if self.game.take().is_some() {
            self.stopped_running.set(self.stopped_running.get() + 1);
        }
    }
    fn background_running(&self) -> bool {
        self.game.get().is_some()
    }
    fn interrupted(&self) -> bool {
        self.interrupted.get()
    }

    /// As [`System`](super::host::System): an action's stdout is shown, not returned, unless the
    /// action is [`CommandSpec::captured`].
    fn exec(&self, cmd: &CommandSpec) -> std::io::Result<ExecOutput> {
        let mut out = self.exec_inner(cmd)?;
        if cmd.purpose == Purpose::Action && !cmd.capture {
            out.stdout.clear();
        }
        Ok(out)
    }
}

impl Fake {
    fn exec_inner(&self, cmd: &CommandSpec) -> std::io::Result<ExecOutput> {
        self.spawned.borrow_mut().push(cmd.clone());
        let line = cmd.line();
        let ok = |stdout: &str| ExecOutput {
            success: true,
            stdout: stdout.to_string(),
            stderr: String::new(),
        };
        if cmd.purpose == Purpose::Check {
            return Ok(self.tools.get(&line).map_or_else(ExecOutput::default, |s| ok(s)));
        }
        let mut fails = self.fail_once.borrow_mut();
        if let Some(i) = fails.iter().position(|p| line.contains(p.as_str())) {
            fails.remove(i);
            return Ok(ExecOutput::default());
        }
        drop(fails);
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["new", name, ..] => {
                let parent = PathBuf::from(Self::arg_after(cmd, "--path").unwrap_or_default());
                let krate = regia_cli::new_project::crate_name_for(name).unwrap_or_default();
                let project = parent.join(&krate);
                std::fs::create_dir_all(project.join("launcher"))?;
                std::fs::write(project.join("Regia.toml"), "[project]\n")?;
                // The templates' launcher: package `<crate>_launcher`, binary `<crate>`.
                std::fs::write(
                    project.join("launcher/Cargo.toml"),
                    format!(
                        "[package]\nname = \"{krate}_launcher\"\n\n[[bin]]\nname = \"{krate}\"\npath = \"src/main.rs\"\n"
                    ),
                )?;
            }
            // The workspace build: every member, the launcher too, but with the editor's features
            // unified in, so `regia run` (the launcher alone) still compiles.
            ["build"] => {
                if let Some(dir) = &cmd.cwd {
                    std::fs::create_dir_all(self.cargo_target(dir))?;
                    self.write_launcher_bin(dir)?;
                }
            }
            ["build", "--manifest-path", manifest, "-p", package] if package.ends_with("_launcher") => {
                let dir = Path::new(manifest).parent().unwrap_or(Path::new("."));
                self.write_launcher_bin(dir)?;
                self.launcher_fresh.set(true);
            }
            [.., "run"] if cmd.background => {
                // `regia run` (under `xvfb-run -a` without a display): compiles first unless fresh.
                let polls = if self.launcher_fresh.get() {
                    self.start_polls
                } else {
                    self.build_polls + self.start_polls
                };
                self.game.set(Some(polls));
                self.launcher_fresh.set(true);
            }
            ["agent", "call", "agent.hello", ..] => {
                let n = self.hellos.get() + 1;
                self.hellos.set(n);
                if self.interrupt_at == Some(n) {
                    self.interrupted.set(true);
                }
                if self.game_exits_at == Some(n) {
                    self.game.set(None);
                }
                return Ok(match self.game.get() {
                    Some(0) => ok("{\n  \"engine\": \"regia\"\n}"),
                    Some(left) => {
                        self.game.set(Some(left - 1));
                        ExecOutput::default()
                    }
                    None => ExecOutput::default(),
                });
            }
            ["agent", "call", "play.wait_until", ..] => {
                return Ok(ok(&format!(
                    "{{\n  \"satisfied\": {},\n  \"frame\": 17\n}}",
                    self.ready
                )));
            }
            ["agent", "call", "seeing.screenshot", ..] => {
                let out = PathBuf::from(Self::arg_after(cmd, "--out").unwrap_or_default());
                let img = image::RgbaImage::from_fn(4, 4, |x, _| {
                    image::Rgba(if x < 2 { [0, 0, 0, 255] } else { [255; 4] })
                });
                img.save(&out).map_err(std::io::Error::other)?;
            }
            _ if cmd.program == "curl" => {
                let url = cmd
                    .args
                    .iter()
                    .find(|a| a.starts_with("file://"))
                    .cloned()
                    .unwrap_or_default();
                let dest = Self::arg_after(cmd, "-o").unwrap_or_default();
                return Ok(match std::fs::copy(url.trim_start_matches("file://"), dest) {
                    Ok(_) => ok(""),
                    Err(_) => ExecOutput::default(),
                });
            }
            _ => {}
        }
        Ok(ok(""))
    }
}

/// Runs `regia setup <args>` on the fake; returns the exit code and stdout.
fn setup(fake: &Fake, args: &[&str]) -> (u8, String) {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        args: SetupArgs,
    }
    let mut argv = vec!["regia-setup"];
    argv.extend_from_slice(args);
    let parsed = W::try_parse_from(argv).expect("arguments parse").args;
    let mut out = Vec::new();
    let engine =
        regia_cli::new_project::is_engine_dir(&fake.root.join("engine")).then(|| fake.root.join("engine"));
    let code = run_with(&parsed, fake, engine, &mut out, false);
    (code, String::from_utf8(out).expect("utf-8"))
}

fn plan_doc(fake: &Fake, extra: &[&str]) -> Value {
    let mut args = vec!["--plan", "--json"];
    args.extend_from_slice(extra);
    let (code, out) = setup(fake, &args);
    assert_eq!(code, EXIT_OK, "{out}");
    serde_json::from_str(&out).expect("plan json")
}

fn row<'a>(plan: &'a Value, id: &str) -> &'a Value {
    plan["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["id"] == id)
        .unwrap_or(&Value::Null)
}

fn ids(plan: &Value) -> Vec<String> {
    plan["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|s| s["id"].as_str().unwrap_or("").to_string())
        .collect()
}

fn events(out: &str) -> Vec<Value> {
    out.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn started(out: &str) -> Vec<String> {
    events(out)
        .iter()
        .filter(|e| e["event"] == "start")
        .map(|e| e["step"].as_str().unwrap_or("").to_string())
        .collect()
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            (
                e.path().to_path_buf(),
                std::fs::read(e.path()).unwrap_or_default(),
            )
        })
        .collect()
}

#[test]
fn plans_list_the_right_steps_with_consent_classes_and_admin_flags_per_os() {
    let consent = |plan: &Value, id: &str| {
        (
            row(plan, id)["consent"].as_str().map(str::to_string),
            row(plan, id)["admin"].as_bool(),
        )
    };

    let arch = Fake::linux("plan_arch", ARCH_RELEASE);
    let plan = plan_doc(&arch, &[]);
    assert_eq!(plan["schema"], 1);
    assert_eq!(plan["kind"], "regia_setup_plan");
    assert_eq!(plan["host"], "linux-x86_64");
    let list = ids(&plan);
    for id in [
        "licence",
        "system_packages",
        "diagnostic_tools",
        "gpu_driver",
        "rust_toolchain",
        "build_tools",
        "path",
        "project",
        "warm_build",
        "verify",
    ] {
        assert!(list.iter().any(|i| i == id), "{id} missing from {list:?}");
    }
    for id in ["windows_build_tools", "xcode_clt"] {
        assert!(!list.iter().any(|i| i == id), "{id} on Linux");
    }
    assert_eq!(consent(&plan, "licence"), (Some("user_only".into()), Some(false)));
    assert_eq!(
        consent(&plan, "system_packages"),
        (Some("admin".into()), Some(true))
    );
    assert_eq!(consent(&plan, "gpu_driver"), (Some("admin".into()), Some(true)));
    assert_eq!(
        consent(&plan, "rust_toolchain"),
        (Some("download".into()), Some(false))
    );
    assert_eq!(
        consent(&plan, "path"),
        (Some("write_outside".into()), Some(false))
    );
    assert_eq!(consent(&plan, "project"), (Some("none".into()), Some(false)));
    let arch_row = DISTRO_PACKAGES
        .iter()
        .find(|d| d.family == "arch")
        .expect("arch row");
    assert_eq!(
        row(&plan, "system_packages")["user_command"],
        arch_row.build_command()
    );
    assert!(row(&plan, "system_packages")["why"].is_string());
    assert_eq!(row(&plan, "system_packages")["download_bytes"], Value::Null);
    assert_eq!(row(&plan, "diagnostic_tools")["optional"], true);
    // Android, Windows-cross and Deck steps are planned but skipped for `targets = desktop`.
    for id in [
        "android_sdk",
        "platform_tools",
        "android_ndk",
        "jdk",
        "gradle",
        "cargo_ndk",
        "android_targets",
        "windows_cross",
        "deck",
    ] {
        assert_eq!(row(&plan, id)["state"], "skipped", "{id}");
    }
    let android = plan_doc(&arch, &["--answer", "targets=android"]);
    assert_eq!(row(&android, "android_ndk")["state"], "todo");
    assert!(
        row(&android, "android_ndk")["download_bytes"]
            .as_u64()
            .is_some_and(|b| b > 1_000_000_000)
    );
    assert_eq!(
        plan["totals"]["needs_user"],
        serde_json::json!(["system_packages"])
    );

    let ubuntu = Fake::linux("plan_ubuntu", UBUNTU_RELEASE);
    let plan = plan_doc(&ubuntu, &[]);
    let deb = DISTRO_PACKAGES
        .iter()
        .find(|d| d.family == "debian")
        .expect("debian row");
    assert_eq!(row(&plan, "system_packages")["user_command"], deb.build_command());
    assert_eq!(
        row(&plan, "diagnostic_tools")["user_command"],
        deb.diagnostic_command()
    );
    let fedora = Fake::linux("plan_fedora", FEDORA_RELEASE);
    let plan = plan_doc(&fedora, &[]);
    assert!(
        row(&plan, "system_packages")["user_command"]
            .as_str()
            .is_some_and(|c| c.starts_with("sudo dnf install gcc gcc-c++ make"))
    );

    let win = Fake::new("plan_windows", "windows");
    let plan = plan_doc(&win, &[]);
    let list = ids(&plan);
    assert!(list.iter().any(|i| i == "windows_build_tools"));
    for id in [
        "system_packages",
        "diagnostic_tools",
        "xcode_clt",
        "windows_cross",
        "deck",
    ] {
        assert!(!list.iter().any(|i| i == id), "{id} on Windows");
    }
    assert_eq!(
        consent(&plan, "windows_build_tools"),
        (Some("admin".into()), Some(true))
    );
    assert_eq!(plan["host"], "windows-x86_64");

    let mac = Fake::new("plan_macos", "macos");
    let plan = plan_doc(&mac, &[]);
    let list = ids(&plan);
    assert!(list.iter().any(|i| i == "xcode_clt"));
    assert!(
        !list
            .iter()
            .any(|i| i == "system_packages" || i == "windows_build_tools")
    );
    assert_eq!(consent(&plan, "xcode_clt"), (Some("admin".into()), Some(true)));
    assert_eq!(row(&plan, "xcode_clt")["user_command"], "xcode-select --install");
}

/// FreeBSD gets the Linux package steps with its own packages, and its own Rust target.
#[test]
fn a_freebsd_host_plans_its_packages_and_its_triple() {
    let mut fake = Fake::new("plan_freebsd", "freebsd");
    fake.os_release = Some("NAME=FreeBSD\nID=freebsd\nVERSION_ID=\"15.2\"\n".to_string());
    let plan = plan_doc(&fake, &[]);
    let packages = row(&plan, "system_packages");
    assert!(
        packages["user_command"]
            .as_str()
            .is_some_and(|c| c.starts_with("pkg install ") && !c.contains("udev")),
        "{packages}"
    );
    let list = ids(&plan);
    for id in ["windows_build_tools", "xcode_clt"] {
        assert!(!list.iter().any(|i| i == id), "{id} on FreeBSD");
    }
    let ready = fake
        .tool("cc --version", "FreeBSD clang version 19.1.7")
        .tool("pkg-config --exists alsa xkbcommon wayland-client", "");
    assert_eq!(row(&plan_doc(&ready, &[]), "system_packages")["state"], "done");
    assert_eq!(
        super::steps::host_triple("freebsd", "x86_64"),
        "x86_64-unknown-freebsd"
    );
}

/// The book's install table and the step's table are one source: they must agree row for row.
#[test]
fn the_book_install_tables_equal_the_system_packages_step() {
    let book =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/start/install.md"))
            .expect("book page");
    let table = |header: &str| -> Vec<(String, String)> {
        let mut rows = Vec::new();
        let mut inside = false;
        for line in book.lines() {
            let t = line.trim();
            if !t.starts_with('|') {
                if inside {
                    break;
                }
                continue;
            }
            let cells: Vec<String> = t
                .trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_string())
                .collect();
            if !inside {
                inside = cells.first().map(String::as_str) == Some("Distribution")
                    && cells.get(1).map(String::as_str) == Some(header);
                continue;
            }
            if cells.iter().all(|c| c.chars().all(|ch| matches!(ch, '-' | ':'))) {
                continue;
            }
            rows.push((cells[0].clone(), cells[1].trim_matches('`').to_string()));
        }
        rows
    };
    let build = table("Command");
    let diag = table("Diagnostic tools");
    let want_build: Vec<(String, String)> = DISTRO_PACKAGES
        .iter()
        .map(|d| (d.label.to_string(), d.build_command()))
        .collect();
    let want_diag: Vec<(String, String)> = DISTRO_PACKAGES
        .iter()
        .map(|d| (d.label.to_string(), d.diagnostic_command()))
        .collect();
    assert_eq!(build, want_build);
    assert_eq!(diag, want_diag);
}

#[test]
fn a_distribution_rustc_of_the_pin_is_done_for_desktop_and_blocked_for_android() {
    let channel = Toolchain::builtin().channel;
    let fake = Fake::linux("distro_rustc", ARCH_RELEASE).tool(
        "rustc --version",
        &format!("rustc {channel} (0123abcd 2026-10-01) (Arch Linux rust 1:{channel}-1)"),
    );
    let desktop = plan_doc(&fake, &[]);
    assert_eq!(row(&desktop, "rust_toolchain")["state"], "done");
    assert_eq!(row(&desktop, "rust_toolchain")["code"], "rustup_missing");
    let android = plan_doc(&fake, &["--answer", "targets=desktop,android"]);
    assert_eq!(row(&android, "rust_toolchain")["state"], "blocked");
    assert_eq!(row(&android, "rust_toolchain")["blocked_by"], "rustup");
    assert_eq!(row(&android, "android_targets")["state"], "blocked");
    // Another version is not the pin: rustup is planned beside it.
    let other = Fake::linux("distro_rustc_old", ARCH_RELEASE)
        .tool("rustc --version", "rustc 1.80.0 (abc 2024-07-21)");
    let plan = plan_doc(&other, &[]);
    assert_eq!(row(&plan, "rust_toolchain")["state"], "todo");
    assert_eq!(row(&plan, "rust_toolchain")["estimate"], true);
    assert!(
        row(&plan, "rust_toolchain")["download_bytes"]
            .as_u64()
            .is_some_and(|b| b > 0)
    );
}

/// The pinned toolchain the plan sizes equals the repository's `rust-toolchain.toml`.
#[test]
fn the_builtin_toolchain_equals_the_repository_pin() {
    let text =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rust-toolchain.toml"))
            .expect("toolchain file");
    assert_eq!(Toolchain::parse(&text), Some(Toolchain::builtin()));
}

#[test]
fn plan_totals_over_the_free_space_give_disk_short_and_run_downloads_nothing() {
    let mut fake = Fake::linux("disk_short", ARCH_RELEASE)
        .tool("cc --version", "cc")
        .tool(&format!("pkg-config {}", super::steps_pkg_config_line()), "");
    fake.free = Some(1_000_000);
    let plan = plan_doc(&fake, &[]);
    let short = plan["totals"]["disk_short"].as_array().expect("disk_short");
    assert!(!short.is_empty(), "{plan}");
    assert_eq!(short[0]["code"], "disk_short");
    assert!(short[0]["missing_bytes"].as_u64().is_some_and(|m| m > 0));
    let (code, out) = setup(
        &fake,
        &["run", "--steps", "rust_toolchain,build_tools", "--yes", "--json"],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(
        events(&out).iter().any(|e| e["code"] == "download_no_space"),
        "{out}"
    );
    assert!(fake.actions().is_empty(), "{:?}", fake.actions());
}

#[test]
fn run_without_steps_executes_only_steps_that_need_no_consent() {
    let fake = Fake::ready_linux("run_none_only");
    fake.engine();
    let (code, out) = setup(&fake, &["run", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let ran = started(&out);
    assert_eq!(ran, ["project"], "{out}");
    for id in &ran {
        assert_eq!(steps::step(id).map(|s| s.consent), Some(Consent::None));
    }
    let actions = fake.actions();
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(actions[0].args[0], "new");
    // The project step passes the engine folder explicitly (spec 125 § 6.1).
    assert_eq!(
        Fake::arg_after(&actions[0], "--engine-source"),
        Some(format!("path:{}", fake.root.join("engine").display()))
    );
    for a in &actions {
        assert!(
            a.env.contains(&("RUSTUP_AUTO_INSTALL".into(), "0".into())),
            "{a:?}"
        );
    }
    assert_eq!(fake.count("curl"), 0);
    assert!(!fake.home().join(".bashrc").exists());
}

#[test]
fn naming_an_admin_step_exits_3_and_spawns_nothing() {
    let fake = Fake::linux("admin_named", ARCH_RELEASE);
    let (code, out) = setup(&fake, &["run", "--steps", "system_packages", "--yes", "--json"]);
    assert_eq!(code, EXIT_NEEDS_USER, "{out}");
    assert!(fake.spawned.borrow().is_empty(), "{:?}", fake.spawned.borrow());
    let ev = events(&out);
    let needs = ev
        .iter()
        .find(|e| e["event"] == "needs_user")
        .expect("needs_user event");
    assert_eq!(needs["step"], "system_packages");
    assert_eq!(
        needs["user_command"],
        DISTRO_PACKAGES
            .iter()
            .find(|d| d.family == "arch")
            .expect("arch")
            .build_command()
    );
    assert_eq!(
        ev.last().expect("end")["needs_user"],
        serde_json::json!(["system_packages"])
    );
    // An unknown step is a usage error.
    let (code, _) = setup(&fake, &["run", "--steps", "nope"]);
    assert_eq!(code, EXIT_USAGE);
}

#[test]
fn the_spawner_refuses_every_elevation_tool() {
    let refused: &[(&str, &[&str])] = &[
        ("sudo", &["pacman", "-S", "x"]),
        ("/usr/bin/sudo", &["true"]),
        ("su", &["-c", "true"]),
        ("doas", &["true"]),
        ("pkexec", &["true"]),
        ("run0", &["true"]),
        ("runas", &["/user:Administrator", "cmd"]),
        (r"C:\Windows\System32\sudo.exe", &["cmd"]),
        ("winget", &["install", "x"]),
        ("msiexec", &["/i", "x.msi"]),
        ("vs_installer.exe", &["modify"]),
        ("vs_BuildTools.exe", &["--passive"]),
        (
            "osascript",
            &["-e", "do shell script \"x\" with administrator privileges"],
        ),
        ("powershell", &["-Command", "Start-Process cmd -Verb RunAs"]),
        ("pwsh", &["-NoProfile", "-Command", "Start-Process", "x"]),
        ("xdotool", &["type", "I accept"]),
        ("ydotool", &["type", "I accept"]),
        ("bash", &["-c", "sudo pacman -S x"]),
        ("sh", &["-c", "true && /usr/bin/doas true"]),
        ("env", &["sudo", "true"]),
    ];
    let fake = Fake::linux("deny", ARCH_RELEASE);
    for (program, args) in refused {
        let spec = CommandSpec::action(
            *program,
            &args.iter().map(|a| (*a).to_string()).collect::<Vec<_>>(),
        );
        let err = fake.spawn(&spec).expect_err(program);
        assert_eq!(err.code, "setup_admin_refused", "{program}");
    }
    assert!(fake.spawned.borrow().is_empty(), "a refused program reached exec");
    for (program, args) in [
        ("osascript", vec!["-e", "display dialog \"hi\""]),
        (
            "powershell",
            vec!["-NoProfile", "-Command", "(Get-PSDrive -Name C).Free"],
        ),
        ("cargo", vec!["build"]),
        ("/home/u/.cargo/bin/rustup", vec!["toolchain", "install"]),
    ] {
        assert_eq!(
            refusal(
                program,
                &args.iter().map(|a| (*a).to_string()).collect::<Vec<_>>()
            ),
            None,
            "{program}"
        );
    }
}

/// A step whose action tries `sudo` is stopped by the spawner, whatever its flags say.
#[test]
fn a_step_action_that_tries_sudo_is_refused() {
    fn sneaky(ctx: &Ctx, _: &mut Vec<steps::Installed>) -> Result<String, SetupError> {
        ctx.host.spawn(&CommandSpec::action(
            "/usr/bin/sudo",
            &["pacman".into(), "-S".into(), "base-devel".into()],
        ))?;
        Ok("installed".into())
    }
    let fake = Fake::ready_linux("sneaky");
    let answers = answers::resolve(&fake, &BTreeMap::new(), &[], None).expect("answers");
    let state = SetupState::default();
    let ctx = Ctx {
        host: &fake,
        answers: &answers,
        state: &state,
        toolchain: Toolchain::builtin(),
    };
    let err = sneaky(&ctx, &mut Vec::new()).expect_err("refused");
    assert_eq!(err.code, "setup_admin_refused");
    assert_eq!(fake.count("sudo"), 0);
}

#[test]
fn an_interrupted_run_resumes_at_the_failed_step() {
    let fake = Fake::ready_linux("resume");
    fake.engine();
    // build_tools ran before, so warm_build needs no consent.
    let mut state = SetupState::default();
    state.record("build_tools", "done", "built", None);
    state.save(&fake.config_dir()).expect("state");
    fake.fail_once.borrow_mut().push("cargo build".into());
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build,verify", "--json"]);
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(
        events(&out)
            .iter()
            .any(|e| e["step"] == "warm_build" && e["event"] == "failed"),
        "{out}"
    );
    let saved = SetupState::load(&fake.config_dir()).expect("state");
    assert_eq!(saved.steps["project"].state, "done");
    assert_eq!(saved.steps["warm_build"].state, "failed");
    assert_eq!(fake.count(" new "), 1);
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build,verify", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(started(&out), ["warm_build", "verify"], "{out}");
    assert!(
        events(&out)
            .iter()
            .any(|e| e["step"] == "project" && e["event"] == "done" && e["already"] == true)
    );
    assert_eq!(fake.count(" new "), 1, "project ran again");
    // The workspace build failed once and ran again; the launcher build ran in warm_build and,
    // as a no-op, in verify.
    assert_eq!(fake.count_exact("cargo build"), 2);
    assert_eq!(fake.count("cargo build --manifest-path"), 2);
    assert_eq!(fake.count("agent call seeing.screenshot"), 1);
}

#[test]
fn a_second_full_run_changes_no_file_and_spawns_only_checks() {
    let fake = Fake::ready_linux("idempotent").var("SHELL", "/bin/bash");
    fake.engine();
    let steps = "rust_toolchain,build_tools,path,project,warm_build,verify";
    let (code, out) = setup(&fake, &["run", "--steps", steps, "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(fake.home().join(".bashrc").is_file());
    let before = snapshot(&fake.root);
    let spawned = fake.spawned.borrow().len();
    let (code, out) = setup(&fake, &["run", "--steps", steps, "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(started(&out).is_empty(), "{out}");
    assert_eq!(snapshot(&fake.root), before);
    let again: Vec<CommandSpec> = fake.spawned.borrow()[spawned..].to_vec();
    assert!(again.iter().all(|c| c.purpose == Purpose::Check), "{again:?}");
}

#[test]
fn the_state_file_round_trips_keeps_unknown_keys_and_refuses_a_newer_schema() {
    let text = r#"{"schema": 1, "kind": "regia_setup_state", "future_key": {"a": 1},
        "answers": {"mode": "copilot"},
        "steps": {"project": {"state": "done", "at": 5, "result": "/p", "later": true}},
        "installed": [{"kind": "toolchain", "step": "rust_toolchain", "value": "1.99.0", "at": 6, "note": "x"}]}"#;
    let state = SetupState::parse(text).expect("parse");
    assert_eq!(state.extra["future_key"], serde_json::json!({"a": 1}));
    assert_eq!(state.steps["project"].extra["later"], true);
    assert_eq!(state.installed[0].extra["note"], "x");
    let dir = regia_test_utils::unique_temp_dir("setup_state_rt");
    state.save(&dir).expect("save");
    let back = SetupState::load(&dir).expect("load");
    assert_eq!(back, state);
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(SetupState::path_in(&dir)).expect("read"))
            .expect("json");
    assert_eq!(written["future_key"]["a"], 1);
    let err = SetupState::parse(r#"{"schema": 2}"#).expect_err("newer");
    assert_eq!(err.code, "setup_state_newer");
    assert!(!err.fix.is_empty());
    std::fs::write(SetupState::path_in(&dir), r#"{"schema": 9}"#).expect("write");
    let fake = Fake::linux("state_newer", ARCH_RELEASE);
    std::fs::create_dir_all(fake.config_dir()).expect("mkdir");
    std::fs::copy(SetupState::path_in(&dir), SetupState::path_in(&fake.config_dir())).expect("copy");
    let (code, out) = setup(&fake, &["status", "--json"]);
    assert_eq!(code, EXIT_FAILED);
    assert!(out.contains("setup_state_newer"), "{out}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn a_hash_mismatch_deletes_the_download() {
    let fake = Fake::linux("download", ARCH_RELEASE);
    let src = fake.root.join("served/regia-tools.tar.gz");
    std::fs::create_dir_all(src.parent().expect("parent")).expect("mkdir");
    std::fs::write(&src, b"archive bytes").expect("write");
    let url = format!("file://{}", src.display());
    let dest = fake.root.join("engine-dl/regia-tools.tar.gz");
    let wrong = download::Expect::Blake3 {
        hash: "0".repeat(64),
        size: 13,
    };
    let err = download::fetch_checked(&fake, &url, &dest, &wrong).expect_err("mismatch");
    assert_eq!(err.code, "download_hash_mismatch");
    assert!(!dest.exists());
    assert!(!dest.with_file_name("regia-tools.tar.gz.part").exists());
    let right = download::Expect::Blake3 {
        hash: blake3::hash(b"archive bytes").to_hex().to_string(),
        size: 13,
    };
    download::fetch_checked(&fake, &url, &dest, &right).expect("download");
    assert_eq!(std::fs::read(&dest).expect("read"), b"archive bytes");
    let spawned = fake.count("curl");
    download::fetch_checked(&fake, &url, &dest, &right).expect("kept");
    assert_eq!(
        fake.count("curl"),
        spawned,
        "a checked file is not downloaded again"
    );
    let gone = format!("file://{}", fake.root.join("missing").display());
    assert_eq!(
        download::fetch_checked(&fake, &gone, &dest.with_file_name("x"), &right)
            .expect_err("missing")
            .code,
        "download_failed"
    );
}

#[test]
fn answers_are_saved_read_and_checked_with_per_os_defaults() {
    let fake = Fake::linux("answers", ARCH_RELEASE);
    let version = regia_core::engine_version::CURRENT.to_string();
    let get = |fake: &Fake| -> Value {
        let (code, out) = setup(fake, &["answers", "get", "--json"]);
        assert_eq!(code, EXIT_OK, "{out}");
        serde_json::from_str(&out).expect("json")
    };
    let doc = get(&fake);
    assert_eq!(
        Path::new(doc["answers"]["engine_dir"].as_str().expect("engine_dir")),
        fake.home()
            .join(".local")
            .join("share")
            .join("regia")
            .join(format!("engine-{version}"))
    );
    assert_eq!(
        Path::new(doc["answers"]["projects_dir"].as_str().expect("projects_dir")),
        fake.home().join("RegiaProjects")
    );
    assert_eq!(doc["answers"]["template"], "first_person");
    assert_eq!(doc["answers"]["mode"], "local");
    assert_eq!(doc["answers"]["targets"], serde_json::json!(["desktop"]));
    assert_eq!(doc["answers"]["project_name"], "My Game");
    let (code, _) = setup(
        &fake,
        &[
            "answers",
            "set",
            "mode=copilot",
            "targets=android",
            "projects_dir=~/Games",
        ],
    );
    assert_eq!(code, EXIT_OK);
    let doc = get(&fake);
    assert_eq!(doc["answers"]["mode"], "copilot");
    assert_eq!(
        doc["answers"]["targets"],
        serde_json::json!(["desktop", "android"])
    );
    assert_eq!(
        Path::new(doc["answers"]["projects_dir"].as_str().expect("projects_dir")),
        fake.home().join("Games")
    );
    let state = SetupState::load(&fake.config_dir()).expect("state");
    assert_eq!(state.regia_path, Some(fake.regia_exe()));
    for bad in [
        "mode=boss",
        "colour=red",
        "template=nope",
        "targets=ios",
        "engine_dir=relative/dir",
        "noequals",
    ] {
        let (code, out) = setup(&fake, &["--json", "answers", "set", bad]);
        assert_eq!(code, EXIT_USAGE, "{bad}");
        assert!(out.contains("setup_answer_invalid"), "{out}");
    }
    let mac = Fake::new("answers_mac", "macos");
    assert_eq!(
        Path::new(
            get(&mac)["answers"]["engine_dir"]
                .as_str()
                .expect("mac engine_dir")
        ),
        mac.home().join("Regia").join(format!("engine-{version}"))
    );
    let win = Fake::new("answers_win", "windows");
    assert_eq!(
        Path::new(
            get(&win)["answers"]["engine_dir"]
                .as_str()
                .expect("win engine_dir")
        ),
        win.home()
            .join("AppData")
            .join("Local")
            .join("Regia")
            .join(format!("e{version}"))
    );
    assert_eq!(
        Path::new(
            get(&win)["answers"]["projects_dir"]
                .as_str()
                .expect("win projects_dir")
        ),
        win.home().join("RegiaProjects")
    );
}

#[test]
fn a_licence_that_needs_acceptance_blocks_all_but_the_bootstrap_steps() {
    let fake = Fake::ready_linux("licence_gate");
    let engine = fake.engine();
    std::fs::write(
        engine.join("licence.ron"),
        "(version: \"1\", title: \"T\", sha256: \"abc\", requires_acceptance: true, summary: [])",
    )
    .expect("write");
    let plan = plan_doc(&fake, &[]);
    let licence = row(&plan, "licence");
    assert_eq!(licence["state"], "todo");
    assert_eq!(licence["code"], "licence_not_accepted");
    let cmd = licence["user_command"].as_str().expect("command");
    assert!(cmd.starts_with(&fake.regia_exe().display().to_string()), "{cmd}");
    assert!(Path::new(cmd.split(' ').next().expect("program")).is_absolute());
    assert_eq!(row(&plan, "project")["state"], "blocked");
    assert_eq!(row(&plan, "project")["blocked_by"], "licence");
    assert!(
        plan["totals"]["needs_user"]
            .as_array()
            .expect("needs_user")
            .iter()
            .any(|v| v == "licence")
    );
    let (code, out) = setup(&fake, &["run", "--steps", "licence", "--json"]);
    assert_eq!(code, EXIT_NEEDS_USER, "{out}");
    // Without licence.ron (or with requires_acceptance false) the step is done by definition.
    std::fs::remove_file(engine.join("licence.ron")).expect("remove");
    assert_eq!(row(&plan_doc(&fake, &[]), "licence")["state"], "done");
}

#[test]
fn the_path_step_writes_one_profile_line_per_shell() {
    for (shell, file) in [
        ("/bin/bash", ".bashrc"),
        ("/usr/bin/zsh", ".zshrc"),
        ("/usr/bin/fish", ".config/fish/conf.d/regia.fish"),
    ] {
        let fake = Fake::ready_linux("path_shell").var("SHELL", shell);
        let engine = fake.engine();
        let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
        assert_eq!(code, EXIT_OK, "{shell}: {out}");
        let text = std::fs::read_to_string(fake.home().join(file)).expect(file);
        let marker_lines: Vec<&str> = text
            .lines()
            .filter(|l| l.contains(steps::PROFILE_MARKER))
            .collect();
        assert_eq!(marker_lines.len(), 1, "{text}");
        let quoted = marker_lines[0]
            .split('"')
            .nth(1)
            .expect("quoted PATH entry in profile line");
        let written_dir = quoted.strip_suffix(":$PATH").unwrap_or(quoted);
        assert_eq!(
            Path::new(written_dir),
            engine.join("target").join("release"),
            "{text}"
        );
        let state = SetupState::load(&fake.config_dir()).expect("state");
        assert!(state.installed.iter().any(|i| i.kind == "profile_line"));
        assert_eq!(row(&plan_doc(&fake, &[]), "path")["state"], "done", "{shell}");
    }
    let fake = Fake::ready_linux("path_unknown").var("SHELL", "/bin/tcsh");
    fake.engine();
    let plan = plan_doc(&fake, &[]);
    assert_eq!(row(&plan, "path")["code"], "path_profile_unknown");
    let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
    assert_eq!(code, EXIT_FAILED);
    assert!(out.contains("path_profile_unknown"), "{out}");
    // Without --yes and without a terminal, a write_outside step asks for consent: exit 3.
    let fake = Fake::ready_linux("path_consent").var("SHELL", "/bin/bash");
    fake.engine();
    let (code, out) = setup(&fake, &["run", "--steps", "path", "--json"]);
    assert_eq!(code, EXIT_NEEDS_USER, "{out}");
    assert!(!fake.home().join(".bashrc").exists());
}

#[test]
fn bare_setup_prints_the_text_plan() {
    let fake = Fake::linux("bare", ARCH_RELEASE);
    let (code, out) = setup(&fake, &[]);
    assert_eq!(code, EXIT_OK);
    assert!(out.starts_with("Regia Engine setup plan"), "{out}");
    assert!(out.contains("[todo] system_packages (admin)"), "{out}");
    assert!(
        out.contains("you run: sudo pacman -S --needed base-devel"),
        "{out}"
    );
}

/// The state file lives in the editor's configuration folder (one resolver for both).
#[test]
fn the_state_file_is_in_the_shared_config_folder() {
    let system = host::System::new();
    let config = system.config_dir().expect("a test process has its own folder");
    assert_eq!(
        Ok(&config),
        regia_core::user_config::resolve_user_config_dir().as_ref()
    );
    assert_eq!(
        SetupState::path_in(&config).file_name().and_then(|n| n.to_str()),
        Some("setup-state.json")
    );
}

/// With no settings folder setup stops with the named error, starts nothing and writes nothing
/// (ADR-16830).
#[test]
fn without_a_settings_folder_setup_stops_and_writes_nothing() {
    let fake = Fake::linux("no-config", ARCH_RELEASE);
    fake.no_config_dir.set(true);
    let files = |root: &Path| std::fs::read_dir(root).expect("root").count();
    let before = files(&fake.root);
    for args in [
        &["--json"][..],
        &["run", "--yes", "--json"],
        &["status", "--json"],
    ] {
        let (code, out) = setup(&fake, args);
        assert_eq!(code, EXIT_FAILED, "{args:?}: {out}");
        assert!(out.contains("config_dir_unresolved"), "{args:?}: {out}");
        assert!(out.contains("REGIA_EDITOR_CONFIG_DIR"), "{args:?}: {out}");
    }
    assert!(fake.spawned.borrow().is_empty());
    assert_eq!(files(&fake.root), before);
}

#[test]
fn a_release_index_sizes_the_engine_archive_and_its_action_is_stubbed() {
    let fake = Fake::ready_linux("release_index");
    let version = regia_core::engine_version::CURRENT.to_string();
    let engine = fake.home().join(format!(".local/share/regia/engine-{version}"));
    std::fs::create_dir_all(&engine).expect("mkdir");
    let tools = steps::tools_archive_name(&version, "x86_64-unknown-linux-gnu", "linux");
    std::fs::write(
        engine.join(steps::RELEASE_INDEX),
        format!(
            "# size sha256 blake3 name\n1000 {s} {b} regia-engine-{version}.tar.gz\n2000 {s} {b} {tools}\n",
            s = "a".repeat(64),
            b = "b".repeat(64)
        ),
    )
    .expect("write");
    let plan = plan_doc(&fake, &[]);
    assert_eq!(plan["answers"]["install_from"], "release");
    assert_eq!(row(&plan, "engine_archive")["state"], "todo");
    assert_eq!(row(&plan, "engine_archive")["download_bytes"], 3000);
    assert_eq!(row(&plan, "build_tools")["state"], "skipped");
    let (code, out) = setup(&fake, &["run", "--steps", "engine_archive", "--yes", "--json"]);
    assert_eq!(code, EXIT_FAILED);
    assert!(out.contains("archive_no_tools_for_host"), "{out}");
    // An archive the bootstrap downloaded beside the index is checked by BLAKE3; a bad one is deleted.
    let bad = engine.join(&tools);
    std::fs::write(&bad, b"not the archive").expect("write");
    let (code, out) = setup(&fake, &["run", "--steps", "engine_archive", "--yes", "--json"]);
    assert_eq!(code, EXIT_FAILED);
    assert!(out.contains("download_hash_mismatch"), "{out}");
    assert!(!bad.exists(), "the archive that failed its hash was kept");
}

#[test]
fn every_error_code_is_lowercase_and_on_the_book_page() {
    let page =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/setup.md"))
            .expect("page");
    for code in super::ERROR_CODES {
        assert!(
            code.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{code}"
        );
        assert!(
            page.contains(&format!("`{code}`")),
            "{code} is not on book/agents/setup.md"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// v08-po-setup-verify: `project,warm_build,verify` on a fresh machine (owed-runs PO-380)

/// A ready Linux machine with an engine and `build_tools` done (so `warm_build` needs no consent).
fn verify_machine(label: &str) -> Fake {
    let fake = Fake::ready_linux(label);
    fake.engine();
    let mut state = SetupState::default();
    state.record("build_tools", "done", "built", None);
    state.save(&fake.config_dir()).expect("state");
    fake
}

fn failed_event(out: &str) -> Option<Value> {
    events(out).into_iter().find(|e| e["event"] == "failed")
}

fn project_of(fake: &Fake) -> PathBuf {
    fake.home().join("RegiaProjects").join("my_game")
}

/// Index of the first spawn whose line contains `needle`.
fn spawn_index(fake: &Fake, needle: &str) -> Option<usize> {
    fake.spawned
        .borrow()
        .iter()
        .position(|c| c.line().contains(needle))
}

/// v08-po-setup-warm-verify (cards-2 PO-380): `regia run` compiles the launcher with its own
/// feature set, which the workspace build does not cover; the stand-in launcher's compile lasts
/// 200 `agent.hello` polls, more than `verify`'s 90 attempts. `warm_build` builds exactly what
/// `regia run` builds, so verify's attempts only wait for the game's start.
#[test]
fn verify_counts_agent_hello_only_once_the_launcher_is_built() {
    let mut fake = verify_machine("warm_verify");
    fake.build_polls = 200;
    fake.start_polls = 3;
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build,verify", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(
        events(&out)
            .iter()
            .any(|e| e["step"] == "verify" && e["event"] == "done"),
        "{out}"
    );
    assert_eq!(
        fake.hellos.get(),
        4,
        "the game answered on its fourth poll: {out}"
    );
    // The launcher build is exactly `regia run`'s: `cargo build` + `launcher_build_args`.
    let project = project_of(&fake);
    let mut expected = vec!["build".to_string()];
    expected.extend(crate::commands::run::launcher_build_args(
        &project,
        "my_game_launcher",
        false,
        false,
    ));
    assert!(
        fake.actions().iter().any(|c| c.program == "cargo"
            && c.args == expected
            && c.cwd.as_deref() == Some(project.as_path())),
        "{:?}",
        fake.actions()
    );
}

/// The same with `verify` alone, after a warm build that did not build the launcher the way
/// `regia run` does (a state file from before this fix, or an engine update): verify builds the
/// launcher in the foreground before it starts the game, so no attempt is spent on a compile.
#[test]
fn verify_alone_builds_the_launcher_before_it_counts_attempts() {
    let mut fake = verify_machine("verify_alone");
    let (code, out) = setup(&fake, &["run", "--steps", "project", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    // The old warm build: the workspace only (the launcher binary exists, with other features).
    let project = project_of(&fake);
    fake.write_launcher_bin(&project).expect("bin");
    let mut state = SetupState::load(&fake.config_dir()).expect("state");
    state.record("warm_build", "done", &project.display().to_string(), None);
    state.save(&fake.config_dir()).expect("state");
    fake.build_polls = 200;
    fake.start_polls = 3;
    let (code, out) = setup(&fake, &["run", "--steps", "verify", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(fake.hellos.get(), 4, "{out}");
    let build = spawn_index(&fake, "cargo build --manifest-path").expect("a launcher build");
    let game = spawn_index(&fake, " run").expect("the game");
    assert!(build < game, "the launcher is built before the game starts");
}

/// v08-po-setup-cargo-target-dir (cards-1 PO-380 run 1): with a user-wide `CARGO_TARGET_DIR`,
/// cargo builds there and never creates `<project>/target`; `warm_build`'s check must look where
/// cargo built, or `verify` is blocked by a step that just finished.
#[test]
fn a_user_wide_cargo_target_dir_counts_for_warm_build_and_verify() {
    let fake = verify_machine("target_dir");
    let shared = fake.root.join("shared-target");
    let fake = fake.var("CARGO_TARGET_DIR", &shared.display().to_string());
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build,verify", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(failed_event(&out).is_none(), "{out}");
    assert!(
        !project_of(&fake).join("target").exists(),
        "cargo built in CARGO_TARGET_DIR only"
    );
    assert!(
        shared
            .join("debug")
            .join(format!("my_game{}", std::env::consts::EXE_SUFFIX))
            .is_file()
    );
}

/// One rule for where cargo builds: the tools' folder (`tools_bin_dir`) and the warm build's check
/// (`warm_build_output`) both follow `CARGO_TARGET_DIR` (absolute, or relative to where cargo
/// runs) and `CARGO_BUILD_TARGET_DIR`, else `<dir>/target`.
#[test]
fn tools_bin_dir_and_the_warm_build_check_agree_on_the_target_dir() {
    let base = Fake::ready_linux("target_rule");
    let engine = base.engine();
    let project = base.root.join("p");
    std::fs::create_dir_all(project.join("launcher")).expect("dir");
    std::fs::write(
        project.join("launcher/Cargo.toml"),
        "[package]\nname = \"p_launcher\"\n\n[[bin]]\nname = \"p\"\n",
    )
    .expect("write");
    let abs = base.root.join("elsewhere");
    // (environment, the engine's target folder, the project's target folder)
    type Case = (Vec<(&'static str, String)>, PathBuf, PathBuf);
    let cases: Vec<Case> = vec![
        (vec![], engine.join("target"), project.join("target")),
        (
            vec![("CARGO_TARGET_DIR", abs.display().to_string())],
            abs.clone(),
            abs.clone(),
        ),
        (
            vec![("CARGO_TARGET_DIR", "out".into())],
            engine.join("out"),
            project.join("out"),
        ),
        (
            vec![("CARGO_BUILD_TARGET_DIR", abs.display().to_string())],
            abs.clone(),
            abs.clone(),
        ),
        (
            vec![
                ("CARGO_TARGET_DIR", abs.display().to_string()),
                ("CARGO_BUILD_TARGET_DIR", "ignored".into()),
            ],
            abs.clone(),
            abs.clone(),
        ),
    ];
    for (vars, engine_target, project_target) in cases {
        let mut fake = Fake::ready_linux("target_rule_case");
        for (k, v) in &vars {
            fake = fake.var(k, v);
        }
        let mut answers = answers::resolve(&fake, &BTreeMap::new(), &[], None).expect("answers");
        answers.engine_dir = engine.clone();
        answers.install_from = "source".into();
        let state = SetupState::default();
        let ctx = Ctx {
            host: &fake,
            answers: &answers,
            state: &state,
            toolchain: Toolchain::builtin(),
        };
        assert_eq!(
            steps::tools_bin_dir(&ctx),
            engine_target.join("release"),
            "{vars:?}"
        );
        assert_eq!(
            steps::warm_build_output(&ctx, &project),
            project_target
                .join("debug")
                .join(format!("p{}", std::env::consts::EXE_SUFFIX)),
            "{vars:?}"
        );
    }
}

/// A step blocked by one the state file records as done, whose result is gone (the target folder
/// was cleaned): the fix says it ran and why it counts as not done, instead of "run it first".
#[test]
fn a_block_by_a_step_that_ran_says_its_result_is_gone() {
    let fake = verify_machine("blocked_done");
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    std::fs::remove_dir_all(project_of(&fake).join("target")).expect("clean");
    let (code, out) = setup(&fake, &["run", "--steps", "verify", "--json"]);
    assert_eq!(code, EXIT_FAILED, "{out}");
    let failed = failed_event(&out).expect("failed");
    assert_eq!(failed["code"], "setup_step_blocked", "{out}");
    assert_eq!(failed["blocked_by"], "warm_build", "{out}");
    let fix = failed["fix"].as_str().unwrap_or_default();
    assert!(fix.contains("ran before") && !fix.contains("first"), "{fix}");
    let plan = plan_doc(&fake, &[]);
    let row = plan["steps"]
        .as_array()
        .and_then(|s| s.iter().find(|r| r["id"] == "warm_build"))
        .cloned()
        .unwrap_or_default();
    assert!(
        row["summary"].as_str().unwrap_or_default().contains("is gone"),
        "{row}"
    );
}

/// v08-po-setup-verify-agent (cards-1 PO-380 run 3): the real host shows an action's stdout
/// instead of returning it, so verify never saw `"satisfied": true` although the game answered it.
/// Agent calls (and the doctor's JSON, and `regia new`'s project path) are captured: verify reads
/// the answer, and on `--json` stdout carries setup's events only.
#[test]
fn verify_reads_the_agent_answers_and_shows_none_of_them() {
    let fake = verify_machine("verify_agent");
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build,verify", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let quiet: Vec<CommandSpec> = fake
        .spawned
        .borrow()
        .iter()
        .filter(|c| {
            c.args
                .first()
                .is_some_and(|a| a == "agent" || a == "doctor" || a == "new")
        })
        .cloned()
        .collect();
    assert!(quiet.len() >= 5, "{quiet:?}");
    assert!(quiet.iter().all(|c| c.capture), "{quiet:?}");
    for line in out.lines() {
        assert!(
            serde_json::from_str::<Value>(line).is_ok(),
            "not an event: {line}"
        );
    }
}

/// A ready condition the game does not reach names the game's answer in the message.
#[test]
fn an_unsatisfied_wait_until_names_the_answer() {
    let mut fake = verify_machine("verify_unready");
    fake.ready = false;
    let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build,verify", "--json"]);
    assert_eq!(code, EXIT_FAILED, "{out}");
    let failed = failed_event(&out).expect("failed");
    assert_eq!(failed["code"], "verify_sample_failed");
    let message = failed["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("ready condition") && message.contains("\"satisfied\": false"),
        "{message}"
    );
    assert!(
        failed["fix"]
            .as_str()
            .unwrap_or_default()
            .contains("setup-verify.log"),
        "{failed}"
    );
}

/// v08-po-setup-verify-orphans: every way verify ends stops the game it started (success, a game
/// that never answers, one that exits, a ready condition not met, Ctrl-C). A game that never
/// answered is not waited for; a game that exits ends the attempts at once.
#[test]
fn every_verify_exit_stops_the_game_it_started() {
    struct Case {
        name: &'static str,
        start_polls: usize,
        exits_at: Option<usize>,
        interrupt_at: Option<usize>,
        ready: bool,
        code: Option<&'static str>,
        hellos: usize,
    }
    let cases = [
        Case {
            name: "success",
            start_polls: 0,
            exits_at: None,
            interrupt_at: None,
            ready: true,
            code: None,
            hellos: 1,
        },
        Case {
            name: "never",
            start_polls: 500,
            exits_at: None,
            interrupt_at: None,
            ready: true,
            code: Some("verify_sample_failed"),
            hellos: 90,
        },
        Case {
            name: "exits",
            start_polls: 500,
            exits_at: Some(3),
            interrupt_at: None,
            ready: true,
            code: Some("verify_sample_failed"),
            hellos: 3,
        },
        Case {
            name: "unready",
            start_polls: 0,
            exits_at: None,
            interrupt_at: None,
            ready: false,
            code: Some("verify_sample_failed"),
            hellos: 1,
        },
        Case {
            name: "ctrl_c",
            start_polls: 500,
            exits_at: None,
            interrupt_at: Some(2),
            ready: true,
            code: Some("setup_interrupted"),
            hellos: 2,
        },
    ];
    for case in cases {
        let mut fake = verify_machine(&format!("verify_exit_{}", case.name));
        let (code, out) = setup(&fake, &["run", "--steps", "project,warm_build", "--json"]);
        assert_eq!(code, EXIT_OK, "{out}");
        // A game slow to start (lavapipe on a loaded host) for the cases that never answer.
        fake.start_polls = case.start_polls;
        fake.game_exits_at = case.exits_at;
        fake.interrupt_at = case.interrupt_at;
        fake.ready = case.ready;
        let (code, out) = setup(&fake, &["run", "--steps", "verify", "--json"]);
        match case.code {
            None => assert_eq!(code, EXIT_OK, "{}: {out}", case.name),
            Some(expected) => {
                assert_eq!(code, EXIT_FAILED, "{}: {out}", case.name);
                assert_eq!(
                    failed_event(&out).expect("failed")["code"],
                    expected,
                    "{}: {out}",
                    case.name
                );
            }
        }
        assert_eq!(fake.hellos.get(), case.hellos, "{}: {out}", case.name);
        assert!(
            fake.game.get().is_none(),
            "{}: the game is still running",
            case.name
        );
        assert!(fake.stops.get() >= 1, "{}", case.name);
        let quit = fake.count("agent call quit.request");
        assert_eq!(
            quit,
            usize::from(case.code.is_none() || case.name == "unready"),
            "{}",
            case.name
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Setup follow-ups (ADR-13679): Windows user Path, connect, editor_prefs, engine_archive unpack,
// and Android sdkmanager installs.

#[test]
fn windows_path_step_updates_user_path_via_powershell_and_is_idempotent() {
    let mut fake = Fake::new("win_path", "windows");
    let engine = fake.engine();
    let bin_dir = engine.join("target").join("release");
    let get_cmd = "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('Path', 'User')\"";
    fake.tools
        .insert(get_cmd.to_string(), r"C:\Users\dev\bin".to_string());

    let plan = plan_doc(&fake, &[]);
    assert_eq!(row(&plan, "path")["state"], "todo");
    assert!(
        row(&plan, "path").get("code").is_none(),
        "Windows path step should not report path_profile_unknown: {}",
        row(&plan, "path")
    );

    let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let actions = fake.actions();
    let set_call = actions
        .iter()
        .find(|c| c.program == "powershell")
        .expect("powershell SetEnvironmentVariable call");
    let new_path = set_call
        .env
        .iter()
        .find(|(k, _)| k == "REGIA_SETUP_NEW_PATH")
        .map(|(_, v)| v.as_str())
        .expect("REGIA_SETUP_NEW_PATH env");
    assert!(
        new_path.contains(&bin_dir.display().to_string()) && new_path.contains(r"C:\Users\dev\bin"),
        "expected existing + engine bin dir, got {new_path}"
    );
    let state = SetupState::load(&fake.config_dir()).expect("state");
    assert!(
        state.installed.iter().any(|i| i.kind == "windows_user_path"),
        "{:?}",
        state.installed
    );

    // Once user Path contains the dir, re-planning marks `path` done without needing a new shell.
    fake.tools.insert(get_cmd.to_string(), new_path.to_string());
    let plan2 = plan_doc(&fake, &[]);
    assert_eq!(row(&plan2, "path")["state"], "done");
}

#[test]
fn connect_command_merges_mcp_json_byte_for_byte_writes_agent_toml_and_removes() {
    let fake = Fake::ready_linux("connect_cmd");
    fake.engine();
    let project = fake.root.join("my_game");
    std::fs::create_dir_all(&project).expect("mkdir project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("write Regia.toml");

    // Pre-existing .mcp.json with two other servers in non-alphabetical order and bespoke spacing.
    let sibling_a = "    \"zeta\":   { \"command\": \"zeta-bin\", \"args\": [\"--fast\"] }";
    let sibling_b = "    \"alpha\": {\"command\":\"alpha-bin\",\"args\":[]}";
    let original = format!("{{\n  \"mcpServers\": {{\n{sibling_a},\n{sibling_b}\n  }}\n}}\n");
    let mcp_path = project.join(".mcp.json");
    std::fs::write(&mcp_path, &original).expect("write .mcp.json");

    // Without --yes off a terminal: exit 3, file untouched.
    let proj_str = project.display().to_string();
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            "claude-code",
            "--mode",
            "copilot",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_NEEDS_USER, "{out}");
    assert_eq!(std::fs::read_to_string(&mcp_path).expect("read"), original);

    // Connect copilot with --yes: preserves sibling bytes and order verbatim.
    // Use the first documented project-scope MCP client and its interactive assistant mode.
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            super::answers::CLIENTS[0],
            "--mode",
            super::answers::MODES[1],
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let merged = std::fs::read_to_string(&mcp_path).expect("read merged");
    let pos_a = merged.find(sibling_a).expect("sibling zeta bytes preserved");
    let pos_b = merged.find(sibling_b).expect("sibling alpha bytes preserved");
    assert!(pos_a < pos_b, "sibling order preserved:\n{merged}");
    let parsed: Value = serde_json::from_str(&merged).expect("valid json");
    assert_eq!(
        parsed["mcpServers"]["regia"]["command"],
        fake.regia_exe().display().to_string()
    );
    let cfg = regia_agent::AgentConfig::load(&project);
    assert!(!cfg.read_only);
    assert!(cfg.permissions.contains("read"));
    assert!(cfg.permissions.contains("play"));
    assert!(cfg.permissions.contains("edit_scene"));
    assert!(!cfg.permissions.contains("build"));

    // Switch to orchestrate: siblings stay byte-identical; build + assets granted.
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            "claude-code",
            "--mode",
            "orchestrate",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let merged2 = std::fs::read_to_string(&mcp_path).expect("read merged2");
    assert!(merged2.contains(sibling_a));
    assert!(merged2.contains(sibling_b));
    let cfg2 = regia_agent::AgentConfig::load(&project);
    assert!(cfg2.permissions.contains("build"));
    assert!(cfg2.permissions.contains("assets"));

    // Remove: deletes only "regia", preserves siblings byte-for-byte, resets agent.toml.
    let (code, out) = setup(
        &fake,
        &["connect", "--project", &proj_str, "--remove", "--yes", "--json"],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let after_rm = std::fs::read_to_string(&mcp_path).expect("read after remove");
    assert_eq!(after_rm, original, "remove restores original siblings verbatim");
    let cfg_rm = regia_agent::AgentConfig::load(&project);
    assert!(!cfg_rm.permissions.contains("build"));
    assert!(cfg_rm.permissions.contains("read"));

    // Unknown client -> exit 2 with connect_client_unknown.
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            "bogus",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("connect_client_unknown"), "{out}");

    // Unparsable .mcp.json -> exit 1 with connect_config_unparsable, bytes untouched.
    let broken = "{ not json";
    std::fs::write(&mcp_path, broken).expect("write broken");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            "claude-code",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("connect_config_unparsable"), "{out}");
    assert_eq!(std::fs::read_to_string(&mcp_path).expect("read"), broken);

    // generic-stdio and generic-http print commands/snippets and do not touch .mcp.json.
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            "generic-stdio",
            "--mode",
            "copilot",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(out.contains("mcp --project"), "{out}");
    assert_eq!(std::fs::read_to_string(&mcp_path).expect("read"), broken);

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            "generic-http",
            "--mode",
            "copilot",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(out.contains("--http") && out.contains("mcp token"), "{out}");
}

#[test]
fn connect_step_is_skipped_in_local_mode_and_runs_in_copilot_mode() {
    let fake = Fake::ready_linux("connect_step");
    fake.engine();
    let local = plan_doc(&fake, &[]);
    assert_eq!(row(&local, "connect")["state"], "skipped");

    let copilot = plan_doc(
        &fake,
        &["--answer", "mode=copilot", "--answer", "client=claude-code"],
    );
    assert_eq!(row(&copilot, "connect")["state"], "blocked");
    assert_eq!(row(&copilot, "connect")["blocked_by"], "project");

    let (code, out) = setup(
        &fake,
        &[
            "run",
            "--steps",
            "project,connect",
            "--yes",
            "--json",
            "--answer",
            "mode=copilot",
            "--answer",
            "client=claude-code",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let after = plan_doc(
        &fake,
        &["--answer", "mode=copilot", "--answer", "client=claude-code"],
    );
    assert_eq!(row(&after, "connect")["state"], "done");
}

#[test]
fn editor_prefs_step_defaults_to_done_and_resets_invalid_quality_tier() {
    let fake = Fake::ready_linux("editor_prefs");
    fake.engine();
    let plan = plan_doc(&fake, &[]);
    assert_eq!(row(&plan, "editor_prefs")["state"], "done");
    assert!(
        row(&plan, "editor_prefs")["summary"]
            .as_str()
            .is_some_and(|s| s.contains("auto")),
        "{}",
        row(&plan, "editor_prefs")
    );

    let prefs_path = fake.config_dir().join("editor_prefs.ron");
    std::fs::create_dir_all(fake.config_dir()).expect("mkdir cfg");
    std::fs::write(
        &prefs_path,
        "(\n    format_version: 1,\n    values: {\n        \"camera.fly_speed\": Float(12.0),\n        \"render.quality_tier\": Text(\"bogus\"),\n    },\n)\n",
    )
    .expect("write bad prefs");
    let bad_plan = plan_doc(&fake, &[]);
    assert_eq!(row(&bad_plan, "editor_prefs")["state"], "todo");

    let (code, out) = setup(&fake, &["run", "--steps", "editor_prefs", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let fixed = std::fs::read_to_string(&prefs_path).expect("read fixed prefs");
    assert!(
        fixed.contains("camera.fly_speed"),
        "other keys preserved:\n{fixed}"
    );
    assert!(!fixed.contains("bogus"), "invalid tier removed:\n{fixed}");
    assert_eq!(row(&plan_doc(&fake, &[]), "editor_prefs")["state"], "done");
}

/// Builds an uncompressed POSIX ustar `.tar.gz` in memory for testing `engine_archive`.
fn build_test_tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    let mut tar = Vec::new();
    for (name, data, mode) in entries {
        let mut header = [0u8; 512];
        let nb = name.as_bytes();
        header[..nb.len()].copy_from_slice(nb);
        let mode_s = format!("{mode:07o}\0");
        header[100..108].copy_from_slice(mode_s.as_bytes());
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_s = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_s.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let sum_s = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(sum_s.as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        if !data.len().is_multiple_of(512) {
            tar.resize(tar.len() + (512 - (data.len() % 512)), 0);
        }
    }
    tar.resize(tar.len() + 1024, 0);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar).expect("gz write");
    enc.finish().expect("gz finish")
}

/// Builds a valid `.zip` (stored entries) in memory for testing Windows `engine_archive` unpack.
fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in entries {
        let off = u32::try_from(out.len()).expect("zip offset");
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc_val = crc.sum();
        let len = u32::try_from(data.len()).expect("zip size");
        let nb = name.as_bytes();
        let nlen = u16::try_from(nb.len()).expect("name len");

        // Local file header.
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc_val.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(data);

        // Central directory header.
        cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc_val.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&nlen.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_off = u32::try_from(out.len()).expect("cd offset");
    let cd_len = u32::try_from(cd.len()).expect("cd len");
    let count = u16::try_from(entries.len()).expect("count");
    out.extend_from_slice(&cd);
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn engine_archive_downloads_verifies_and_unpacks_tar_gz_and_zip() {
    let version = regia_core::engine_version::CURRENT.to_string();
    let served = regia_test_utils::unique_temp_dir("setup_release_served");
    let source_name = format!("regia-engine-{version}.tar.gz");
    let tools_linux = steps::tools_archive_name(&version, "x86_64-unknown-linux-gnu", "linux");
    let tools_win = steps::tools_archive_name(&version, "x86_64-pc-windows-msvc", "windows");

    let source_bytes = build_test_tar_gz(&[
        (
            &format!("regia-engine-{version}/Cargo.toml"),
            b"[workspace]\n",
            0o644,
        ),
        (
            &format!("regia-engine-{version}/crates/regia/Cargo.toml"),
            b"[package]\nname = \"regia\"\n",
            0o644,
        ),
    ]);
    let tools_linux_bytes = build_test_tar_gz(&[
        ("regia-tools/bin/regia", b"#!/bin/sh\n", 0o755),
        ("regia-tools/bin/VERSION", version.as_bytes(), 0o644),
    ]);
    let tools_win_bytes = build_test_zip(&[("bin/regia.exe", b"MZ"), ("bin/VERSION", version.as_bytes())]);

    std::fs::write(served.join(&source_name), &source_bytes).expect("write source");
    std::fs::write(served.join(&tools_linux), &tools_linux_bytes).expect("write tools linux");
    std::fs::write(served.join(&tools_win), &tools_win_bytes).expect("write tools win");

    let index_line = |name: &str, bytes: &[u8]| {
        format!(
            "{} {} {} {name}\n",
            bytes.len(),
            "0".repeat(64),
            blake3::hash(bytes).to_hex()
        )
    };
    let index_text = format!(
        "{}{}{}",
        index_line(&source_name, &source_bytes),
        index_line(&tools_linux, &tools_linux_bytes),
        index_line(&tools_win, &tools_win_bytes),
    );

    // Linux (.tar.gz + .tar.gz) download + unpack.
    let fake = Fake::ready_linux("engine_archive_linux").var(
        steps::RELEASE_BASE_URL_ENV,
        &format!("file://{}", served.display()),
    );
    let engine_dir = fake.home().join(format!(".local/share/regia/engine-{version}"));
    std::fs::create_dir_all(&engine_dir).expect("mkdir engine");
    std::fs::write(engine_dir.join(steps::RELEASE_INDEX), &index_text).expect("write index");

    let (code, out) = setup(&fake, &["run", "--steps", "engine_archive", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(regia_cli::new_project::is_engine_dir(&engine_dir));
    assert!(engine_dir.join("bin/regia").is_file());
    assert_eq!(row(&plan_doc(&fake, &[]), "engine_archive")["state"], "done");

    // Windows (.tar.gz + .zip) download + unpack.
    let fake_w = Fake::new("engine_archive_win", "windows").var(
        steps::RELEASE_BASE_URL_ENV,
        &format!("file://{}", served.display()),
    );
    let engine_w = fake_w.home().join(format!("AppData/Local/Regia/e{version}"));
    std::fs::create_dir_all(&engine_w).expect("mkdir engine_w");
    std::fs::write(engine_w.join(steps::RELEASE_INDEX), &index_text).expect("write index");
    let (code, out) = setup(&fake_w, &["run", "--steps", "engine_archive", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(regia_cli::new_project::is_engine_dir(&engine_w));
    assert!(engine_w.join("bin/regia.exe").is_file());

    // Non-empty unrelated folder is refused with engine_dir_not_empty.
    let fake_dirty = Fake::ready_linux("engine_archive_dirty").var(
        steps::RELEASE_BASE_URL_ENV,
        &format!("file://{}", served.display()),
    );
    let dirty_dir = fake_dirty
        .home()
        .join(format!(".local/share/regia/engine-{version}"));
    std::fs::create_dir_all(&dirty_dir).expect("mkdir dirty");
    std::fs::write(dirty_dir.join(steps::RELEASE_INDEX), &index_text).expect("write index");
    std::fs::write(dirty_dir.join("stray.txt"), b"keep out").expect("write stray");
    let (code, out) = setup(
        &fake_dirty,
        &["run", "--steps", "engine_archive", "--yes", "--json"],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("engine_dir_not_empty"), "{out}");

    // An engine folder that is not an unpacked release keeps every file: a checkout (`.git` as a
    // folder or, in a worktree, as a file; also with tools of another version, which the step wants
    // to replace) and a plain source tree.
    let trees: [(&str, &[&str]); 4] = [
        ("checkout", &[".git/HEAD", "notes.txt"]),
        ("worktree", &[".git"]),
        ("checkout_with_bin", &[".git/HEAD", "bin/regia", "bin/VERSION"]),
        ("source_tree", &["notes.txt"]),
    ];
    for (tag, files) in trees {
        let fake = Fake::ready_linux(&format!("engine_archive_{tag}")).var(
            steps::RELEASE_BASE_URL_ENV,
            &format!("file://{}", served.display()),
        );
        let dir = fake.home().join(format!(".local/share/regia/engine-{version}"));
        for file in files.iter().chain(&["crates/regia/Cargo.toml"]) {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, b"mine").expect("write");
        }
        std::fs::write(dir.join(steps::RELEASE_INDEX), &index_text).expect("write index");
        let (code, out) = setup(
            &fake,
            &[
                "run",
                "--steps",
                "engine_archive",
                "--yes",
                "--json",
                "--answer",
                "install_from=release",
            ],
        );
        assert_eq!(code, EXIT_FAILED, "{tag}: {out}");
        assert!(out.contains("engine_dir_not_empty"), "{tag}: {out}");
        for file in files {
            assert_eq!(std::fs::read(dir.join(file)).expect(file), b"mine", "{tag}");
        }
    }

    // Path traversal inside archive is refused.
    let evil_tar = build_test_tar_gz(&[("../escape.txt", b"nope", 0o644)]);
    let evil_path = served.join("evil.tar.gz");
    std::fs::write(&evil_path, &evil_tar).expect("write evil");
    let err = super::archive::unpack_archive(&evil_path, &served.join("out"), false, None)
        .expect_err("traversal refused");
    assert_eq!(err.code, "setup_step_failed");

    let _ = std::fs::remove_dir_all(&served);
}

/// Names Windows opens as another path (`.. ` is `..`) or as a device are refused on every host.
#[test]
fn unpack_refuses_names_windows_reads_differently() {
    let root = regia_test_utils::unique_temp_dir("setup-windows-names");
    for (n, name) in [".. /escape.txt", ".. ./escape.txt", "CON.txt", "bin/NUL"]
        .iter()
        .enumerate()
    {
        let tar = root.join(format!("{n}.tar.gz"));
        std::fs::write(&tar, build_test_tar_gz(&[(name, b"nope", 0o644)])).expect("tar");
        let zip = root.join(format!("{n}.zip"));
        std::fs::write(&zip, build_test_zip(&[(name, b"nope")])).expect("zip");
        for archive in [tar, zip] {
            let dest = root.join(format!("out-{n}"));
            let err = super::archive::unpack_archive(&archive, &dest, false, None)
                .expect_err(&format!("{name:?} in {}", archive.display()));
            assert_eq!(err.code, "setup_step_failed");
            assert!(!dest.exists(), "{name:?} was refused before anything was written");
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn android_platform_tools_and_ndk_install_through_sdkmanager_when_present() {
    let fake = Fake::ready_linux("android_sdkmgr");
    fake.engine();
    let sdk = fake.root.join("Android").join("Sdk");
    let sdkmgr = sdk
        .join("cmdline-tools")
        .join("latest")
        .join("bin")
        .join("sdkmanager");
    std::fs::create_dir_all(sdkmgr.parent().expect("parent")).expect("mkdir");
    std::fs::write(&sdkmgr, b"#!/bin/sh\n").expect("write sdkmanager");
    let fake = fake.var("ANDROID_HOME", &sdk.display().to_string());

    let (code, out) = setup(
        &fake,
        &[
            "run",
            "--steps",
            "platform_tools,android_ndk",
            "--yes",
            "--json",
            "--answer",
            "targets=android",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let actions = fake.actions();
    assert!(
        actions
            .iter()
            .any(|c| Path::new(&c.program) == sdkmgr && c.args.iter().any(|a| a == "platform-tools")),
        "{actions:?}"
    );
    assert!(
        actions.iter().any(|c| {
            Path::new(&c.program) == sdkmgr && c.args.iter().any(|a| a == steps::ANDROID_NDK_PACKAGE)
        }),
        "{actions:?}"
    );
    let state = SetupState::load(&fake.config_dir()).expect("state");
    assert!(
        state
            .installed
            .iter()
            .any(|i| i.kind == "android_package" && i.value.as_deref() == Some("platform-tools"))
    );
    assert!(
        state
            .installed
            .iter()
            .any(|i| i.kind == "android_package" && i.value.as_deref() == Some(steps::ANDROID_NDK_PACKAGE))
    );

    // Without sdkmanager, platform_tools falls back to setup_step_manual.
    let fake_no_sdk = Fake::ready_linux("android_no_sdkmgr");
    fake_no_sdk.engine();
    let (code, out) = setup(
        &fake_no_sdk,
        &[
            "run",
            "--steps",
            "platform_tools",
            "--yes",
            "--json",
            "--answer",
            "targets=android",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("setup_step_manual"), "{out}");
}

fn project_dir(fake: &Fake, name: &str) -> std::path::PathBuf {
    let project = fake.root.join(name);
    std::fs::create_dir_all(&project).expect("mkdir project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("write Regia.toml");
    project
}

/// The `.codex`, `.gemini` and VS Code writers keep unrelated keys, back up before an overwrite, and
/// `--remove` restores the fixture. Cursor has no writer.
#[test]
fn documented_clients_merge_round_trip_and_honor_scope() {
    let mut fake = Fake::ready_linux("connect_clients");
    fake.engine();
    let project = project_dir(&fake, "my_game");
    let proj = project.display().to_string();

    let codex_original = "# zeta stays\n[mcp_servers.zeta]\ncommand = \"zeta\" # keep\n\n\
        [mcp_servers.alpha]\ncommand = \"alpha\"\n";
    let codex_path = project.join(".codex").join("config.toml");
    std::fs::create_dir_all(codex_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&codex_path, codex_original).expect("fixture");

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--mode",
            "copilot",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_NEEDS_USER, "{out}");
    assert_eq!(
        std::fs::read_to_string(&codex_path).expect("read"),
        codex_original
    );
    assert!(!codex_path.with_extension("toml.bak").exists());

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--mode",
            "copilot",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(out.contains("mcp_servers.regia"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&codex_path).expect("read"),
        codex_original
    );
    assert!(!codex_path.with_extension("toml.bak").exists());

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let merged = std::fs::read_to_string(&codex_path).expect("merged");
    assert!(merged.starts_with(codex_original), "{merged}");
    assert!(merged.contains("command = \"regia\"\n"), "{merged}");
    assert!(merged.contains("args = [\"agent\", \"--stdio\"]\n"), "{merged}");
    assert!(!merged.contains(&fake.regia_exe().display().to_string()));
    let bak = std::fs::read_to_string(codex_path.with_extension("toml.bak")).expect("bak");
    assert_eq!(bak, codex_original);

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(
        std::fs::read_to_string(codex_path.with_extension("toml.bak")).expect("bak"),
        codex_original,
        "an identical write does not replace the backup"
    );

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--remove",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(
        std::fs::read_to_string(&codex_path).expect("removed"),
        codex_original
    );

    let gemini_original = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \
        \"zeta\": {\"command\": \"z\"},\n    \"alpha\": {\"command\": \"a\"}\n  }\n}\n";
    let gemini_path = project.join(".gemini").join("settings.json");
    std::fs::create_dir_all(gemini_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&gemini_path, gemini_original).expect("fixture");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "gemini-cli",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(out.contains("gemini mcp add regia regia agent --stdio"), "{out}");
    let gemini_merged = std::fs::read_to_string(&gemini_path).expect("gemini");
    assert!(gemini_merged.contains("\"theme\": \"dark\""), "{gemini_merged}");
    assert!(
        gemini_merged.contains("\"zeta\": {\"command\": \"z\"}"),
        "{gemini_merged}"
    );
    assert!(
        gemini_merged.contains("\"alpha\": {\"command\": \"a\"}"),
        "{gemini_merged}"
    );
    let parsed: Value = serde_json::from_str(&gemini_merged).expect("json");
    assert_eq!(parsed["mcpServers"]["regia"]["command"], "regia");
    assert_eq!(parsed["mcpServers"]["regia"]["args"][1], "--stdio");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "gemini-cli",
            "--remove",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(
        std::fs::read_to_string(&gemini_path).expect("restored"),
        gemini_original
    );

    let vscode_original = "{\n  \"mcpServers\": {\n    \"zeta\": {\"command\": \"z\"},\n    \
        \"alpha\": {\"command\": \"a\"}\n  }\n}\n";
    let vscode_path = project.join(".mcp.json");
    std::fs::write(&vscode_path, vscode_original).expect("fixture");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "vscode",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(out.contains("chat.mcp.workspaceRootConfig.enabled"), "{out}");
    let vscode_merged = std::fs::read_to_string(&vscode_path).expect("vscode");
    assert!(
        vscode_merged.contains("\"zeta\": {\"command\": \"z\"}"),
        "{vscode_merged}"
    );
    let parsed: Value = serde_json::from_str(&vscode_merged).expect("json");
    assert_eq!(parsed["mcpServers"]["regia"]["type"], "stdio");
    assert_eq!(parsed["mcpServers"]["regia"]["command"], "regia");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "vscode",
            "--remove",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(
        std::fs::read_to_string(&vscode_path).expect("restored"),
        vscode_original
    );

    let legacy_original = "{\n  \"editor.fontSize\": 14,\n  \"servers\": {\n    \
        \"zeta\": {\"type\": \"stdio\", \"command\": \"z\"},\n    \
        \"alpha\": {\"type\": \"stdio\", \"command\": \"a\"}\n  }\n}\n";
    let legacy_path = project.join(".vscode").join("mcp.json");
    std::fs::create_dir_all(legacy_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&legacy_path, legacy_original).expect("fixture");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--vscode-legacy",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("connect_flag_mismatch"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&legacy_path).expect("untouched"),
        legacy_original
    );

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "vscode",
            "--scope",
            "user",
            "--vscode-legacy",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("connect_flag_mismatch"), "{out}");

    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "vscode",
            "--vscode-legacy",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(out.contains("2027-02"), "{out}");
    let legacy_merged = std::fs::read_to_string(&legacy_path).expect("legacy");
    assert!(
        legacy_merged.contains("\"editor.fontSize\": 14"),
        "{legacy_merged}"
    );
    assert!(legacy_merged.contains("\"zeta\": {\"type\": \"stdio\", \"command\": \"z\"}"));
    let parsed: Value = serde_json::from_str(&legacy_merged).expect("json");
    assert_eq!(parsed["servers"]["regia"]["type"], "stdio");
    assert!(parsed["mcpServers"].is_null());
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "vscode",
            "--vscode-legacy",
            "--remove",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert_eq!(
        std::fs::read_to_string(&legacy_path).expect("restored"),
        legacy_original
    );

    let user_codex = fake.home().join(".codex").join("config.toml");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "codex",
            "--scope",
            "user",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(user_codex.is_file(), "{}", user_codex.display());
    let user_text = std::fs::read_to_string(&user_codex).expect("user");
    assert!(user_text.contains("[mcp_servers.regia]"), "{user_text}");

    let copilot_home = fake.home().join("copilot-custom");
    fake.env
        .insert("COPILOT_HOME".into(), copilot_home.display().to_string());
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "vscode",
            "--scope",
            "user",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let copilot_file = copilot_home.join("mcp-config.json");
    let copilot_text = std::fs::read_to_string(&copilot_file).expect("copilot");
    let parsed: Value = serde_json::from_str(&copilot_text).expect("json");
    assert_eq!(parsed["mcpServers"]["regia"]["args"][0], "agent");

    for client in ["cursor", "unlisted-client"] {
        let (code, out) = setup(
            &fake,
            &[
                "connect",
                "--project",
                &proj,
                "--client",
                client,
                "--yes",
                "--json",
            ],
        );
        assert_eq!(code, EXIT_USAGE, "{client}: {out}");
        assert!(out.contains("connect_client_unknown"), "{client}: {out}");
    }
}

/// A Windows host resolves the user file through `USERPROFILE`.
#[test]
fn documented_client_user_scope_uses_userprofile_on_windows() {
    let fake = Fake::new("connect_win", "windows");
    let project = project_dir(&fake, "my_game");
    let proj = project.display().to_string();
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj,
            "--client",
            "gemini-cli",
            "--scope",
            "user",
            "--mode",
            "copilot",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let path = fake.home().join(".gemini").join("settings.json");
    assert!(path.is_file(), "{}", path.display());
    let text = std::fs::read_to_string(&path).expect("settings");
    assert!(text.contains("\"regia\""), "{text}");
    assert!(!fake.root.join("my_game").join(".gemini").exists());
}

/// The setup step for a documented client is done once the project file matches a fresh render.
#[test]
fn connect_codex_step_is_done_when_the_project_file_matches() {
    let fake = Fake::ready_linux("connect_codex_step");
    fake.engine();
    let (code, out) = setup(
        &fake,
        &[
            "run",
            "--steps",
            "project,connect",
            "--yes",
            "--json",
            "--answer",
            "mode=copilot",
            "--answer",
            "client=codex",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");
    let after = plan_doc(&fake, &["--answer", "mode=copilot", "--answer", "client=codex"]);
    assert_eq!(row(&after, "connect")["state"], "done", "{after}");
}

#[test]
fn setup_connect_maps_seat_and_refuses_off() {
    let fake = Fake::ready_linux("seat_connect");
    fake.engine();
    let project = fake.root.join("seat_game");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("manifest");
    let path = project.display().to_string();
    for (mode, seat) in [
        ("copilot", "assist"),
        ("orchestrate", "drive"),
        ("local", "assist"),
    ] {
        let (code, out) = setup(
            &fake,
            &[
                "connect",
                "--project",
                &path,
                "--mode",
                mode,
                "--client",
                "generic-stdio",
                "--yes",
            ],
        );
        assert_eq!(code, EXIT_OK, "{out}");
        let text = std::fs::read_to_string(project.join("Regia.toml")).expect("manifest");
        let doc: toml::Value = toml::from_str(&text).expect("TOML");
        assert_eq!(doc["agent"]["seat"].as_str(), Some(seat));
    }
    let (code, out) = setup(&fake, &["connect", "--project", &path, "--mode", "local"]);
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(!project.join(".mcp.json").exists());
    std::fs::write(project.join("Regia.toml"), "[agent]\nseat = \"off\"\n").expect("manifest");
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &path,
            "--mode",
            "orchestrate",
            "--client",
            "generic-stdio",
            "--yes",
            "--json",
        ],
    );
    assert_ne!(code, EXIT_OK, "{out}");
    assert!(out.contains("seat_off"), "{out}");
    let refusal: Value = serde_json::from_str(&out).expect("structured refusal");
    assert_eq!(refusal["code"], "seat_off", "{out}");
    assert_eq!(refusal["ok"], false, "{out}");
    assert_eq!(
        std::fs::read_to_string(project.join("Regia.toml")).expect("manifest"),
        "[agent]\nseat = \"off\"\n"
    );
}

#[test]
fn setup_remove_preserves_seat_unless_off_is_requested() {
    let fake = Fake::ready_linux("seat_remove");
    fake.engine();
    let project = fake.root.join("seat_game");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\n[agent]\nseat=\"drive\"\n").expect("manifest");
    let path = project.display().to_string();
    for (extra, expected) in [(false, "drive"), (true, "off")] {
        let mut args = vec!["connect", "--project", &path, "--remove", "--yes"];
        if extra {
            args.extend(["--seat", "off"]);
        }
        let (code, out) = setup(&fake, &args);
        assert_eq!(code, EXIT_OK, "{out}");
        let text = std::fs::read_to_string(project.join("Regia.toml")).expect("manifest");
        let doc: toml::Value = toml::from_str(&text).expect("TOML");
        assert_eq!(doc["agent"]["seat"].as_str(), Some(expected));
    }
}

/// A stored ZIP entry whose declared size is not its data's: the size limits count the declared
/// one, so the entry is refused as a compressed one is.
#[test]
fn a_stored_zip_entry_of_another_size_is_refused() {
    let fake = Fake::ready_linux("zip_stored_size");
    let mut zip = build_test_zip(&[("a.txt", b"four")]);
    let central = zip
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .expect("central directory");
    let path = fake.root.join("a.zip");
    std::fs::write(&path, &zip).expect("zip");
    super::archive::unpack_archive(&path, &fake.root.join("good"), false, None).expect("a true size");
    zip[central + 24..central + 28].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(&path, &zip).expect("zip");
    let err =
        super::archive::unpack_archive(&path, &fake.root.join("bad"), false, None).expect_err("another size");
    assert!(err.message.contains("size mismatch"), "{}", err.message);
}

/// Every file under `dir` with its bytes.
fn files_of(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                out.insert(path.clone(), std::fs::read(&path).expect("file"));
            }
        }
    }
    out
}

/// `connect --dry-run` writes nothing at all: not the seat, not the assistant credential, not the
/// client file, and `--remove --dry-run` needs no consent and removes nothing.
#[test]
fn a_connect_dry_run_changes_no_file() {
    let fake = Fake::ready_linux("connect_dry");
    fake.engine();
    let project = fake.root.join("dry_game");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("manifest");
    let path = project.display().to_string();
    let base = ["connect", "--project", &path];
    let before = files_of(&fake.root);
    for extra in [
        &["--mode", "orchestrate"][..],
        &["--mode", "local"][..],
        &["--client", "codex"][..],
        &["--client", "generic-stdio"][..],
        &["--client", "generic-http"][..],
        &["--remove"][..],
        &["--remove", "--client", "codex", "--seat", "off"][..],
    ] {
        let (code, out) = setup(&fake, &[&base[..], extra, &["--dry-run"]].concat());
        assert_eq!(code, EXIT_OK, "{extra:?}: {out}");
        assert_eq!(files_of(&fake.root), before, "{extra:?}");
    }

    let (code, out) = setup(&fake, &[&base[..], &["--yes"]].concat());
    assert_eq!(code, EXIT_OK, "{out}");
    let connected = files_of(&fake.root);
    let (code, out) = setup(
        &fake,
        &[&base[..], &["--remove", "--seat", "off", "--dry-run"]].concat(),
    );
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(
        out.lines().any(|l| l.starts_with('-') && l.contains("regia")),
        "the diff is printed: {out}"
    );
    assert_eq!(files_of(&fake.root), connected);
}

/// A client file that cannot be edited is found before the project's seat and credential change.
#[test]
fn a_connect_that_cannot_edit_the_client_file_changes_nothing() {
    let fake = Fake::ready_linux("connect_bad_client_file");
    fake.engine();
    let project = fake.root.join("bad_game");
    std::fs::create_dir_all(project.join(".codex")).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("manifest");
    std::fs::write(project.join(".codex/config.toml"), "not = = toml\n").expect("client file");
    let path = project.display().to_string();
    let before = files_of(&fake.root);
    let (code, out) = setup(
        &fake,
        &["connect", "--project", &path, "--client", "codex", "--yes"],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert_eq!(files_of(&fake.root), before);
}

/// `--remove` for a client with a documented file revokes what `connect` gave: the assistant
/// credential goes, and `--seat off` is honoured.
#[test]
fn removing_a_documented_client_revokes_the_credential_and_the_seat() {
    let fake = Fake::ready_linux("connect_documented_remove");
    fake.engine();
    let project = fake.root.join("revoked_game");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("manifest");
    let path = project.display().to_string();
    let base = ["connect", "--project", &path, "--client", "codex", "--yes"];
    let (code, out) = setup(&fake, &base);
    assert_eq!(code, EXIT_OK, "{out}");
    let credential = regia_agent::endpoint::agent_dir(&project).join("assistant-token");
    assert!(credential.is_file(), "connect wrote the credential");
    let (code, out) = setup(&fake, &[&base[..], &["--remove", "--seat", "off"]].concat());
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(!credential.exists(), "the credential is gone");
    let text = std::fs::read_to_string(project.join("Regia.toml")).expect("manifest");
    let doc: toml::Value = toml::from_str(&text).expect("TOML");
    assert_eq!(doc["agent"]["seat"].as_str(), Some("off"));
}

/// The `jdk` step reads the version line as the Android package build does: a JVM notice before it
/// may quote other numbers, and an early-access version has a suffix.
#[test]
fn the_jdk_check_reads_the_version_line() {
    for (text, state) in [
        (
            "Picked up JAVA_TOOL_OPTIONS: -Dnote=\"21\"\nopenjdk version \"11.0.2\" 2019-01-15",
            "todo",
        ),
        (
            "Picked up JAVA_TOOL_OPTIONS: -Dnote=\"8\"\nopenjdk version \"17.0.9\" 2023-10-17",
            "done",
        ),
        ("openjdk version \"22-ea\" 2024-03-19", "done"),
        ("java version \"1.8.0_352\"", "todo"),
    ] {
        let fake = Fake::ready_linux("jdk_version").tool("java -version", text);
        fake.engine();
        let plan = plan_doc(&fake, &["--answer", "targets=android"]);
        assert_eq!(
            row(&plan, "jdk")["state"] == "done",
            state == "done",
            "{text}: {plan}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Setup install automation regressions (fresh/existing/rollback/uninstall, sandboxed)

/// Runs `regia setup <args>` on the fake, returning an error string if CLI parsing fails.
fn try_setup(fake: &Fake, args: &[&str]) -> Result<(u8, String), String> {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        args: SetupArgs,
    }
    let mut argv = vec!["regia-setup"];
    argv.extend_from_slice(args);
    let parsed = W::try_parse_from(argv).map_err(|e| e.to_string())?.args;
    let mut out = Vec::new();
    let engine =
        regia_cli::new_project::is_engine_dir(&fake.root.join("engine")).then(|| fake.root.join("engine"));
    let code = run_with(&parsed, fake, engine, &mut out, false);
    Ok((code, String::from_utf8(out).expect("utf-8")))
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let dir = regia_test_utils::unique_temp_dir("setup_sha256_helper");
    let file = dir.join("payload.bin");
    std::fs::write(&file, bytes).expect("write payload");
    let hex = regia_pt::sha256_file_hex(&file).expect("sha256");
    let _ = std::fs::remove_dir_all(&dir);
    hex
}

#[test]
fn kib_setup_install_automation_engine_archive_fresh_index_download_and_rollback() {
    let version = regia_core::engine_version::CURRENT.to_string();
    let served = regia_test_utils::unique_temp_dir("kib_engine_archive_served");
    let source_name = format!("regia-engine-{version}.tar.gz");
    let tools_linux = steps::tools_archive_name(&version, "x86_64-unknown-linux-gnu", "linux");

    let source_bytes = build_test_tar_gz(&[
        (
            &format!("regia-engine-{version}/Cargo.toml"),
            b"[workspace]\n",
            0o644,
        ),
        (
            &format!("regia-engine-{version}/crates/regia/Cargo.toml"),
            b"[package]\nname = \"regia\"\n",
            0o644,
        ),
    ]);
    let tools_ok_bytes = build_test_tar_gz(&[
        ("regia-tools/bin/regia", b"#!/bin/sh\necho ok\n", 0o755),
        ("regia-tools/bin/VERSION", version.as_bytes(), 0o644),
    ]);
    let index_line = |name: &str, bytes: &[u8]| {
        format!(
            "{} {} {} {name}\n",
            bytes.len(),
            sha256_hex_bytes(bytes),
            blake3::hash(bytes).to_hex()
        )
    };
    let index_ok = format!(
        "{}{}",
        index_line(&source_name, &source_bytes),
        index_line(&tools_linux, &tools_ok_bytes),
    );
    std::fs::write(served.join(&source_name), &source_bytes).expect("write source");
    std::fs::write(served.join(&tools_linux), &tools_ok_bytes).expect("write tools");
    std::fs::write(served.join(steps::RELEASE_INDEX), &index_ok).expect("write index");

    // 1. Fresh install: engine_dir does NOT exist yet and has NO pre-staged regia-release-hashes.txt.
    // Setting REGIA_RELEASE_BASE_URL must let plan and run fetch the release index automatically.
    let fake_fresh = Fake::ready_linux("kib_archive_fresh").var(
        steps::RELEASE_BASE_URL_ENV,
        &format!("file://{}", served.display()),
    );
    let fresh_engine = fake_fresh
        .home()
        .join(format!(".local/share/regia/engine-{version}"));
    let plan = plan_doc(&fake_fresh, &["--answer", "install_from=release"]);
    assert_eq!(row(&plan, "engine_archive")["state"], "todo");
    assert!(
        row(&plan, "engine_archive").get("code").is_none(),
        "with REGIA_RELEASE_BASE_URL set, plan must not report archive_no_tools_for_host: {}",
        row(&plan, "engine_archive")
    );
    let (code, out) = setup(
        &fake_fresh,
        &[
            "run",
            "--steps",
            "engine_archive",
            "--yes",
            "--json",
            "--answer",
            "install_from=release",
        ],
    );
    assert_eq!(
        code, EXIT_OK,
        "fresh archive install must fetch index and unpack: {out}"
    );
    assert!(regia_cli::new_project::is_engine_dir(&fresh_engine));
    assert!(fresh_engine.join("bin/regia").is_file());
    assert_eq!(
        row(
            &plan_doc(&fake_fresh, &["--answer", "install_from=release"]),
            "engine_archive"
        )["state"],
        "done"
    );

    // 2. Rollback on engine_version_mismatch: tools archive VERSION disagrees after source unpack.
    // engine_dir must NOT be left half-unpacked with source files or mismatched bin/regia.
    let served_bad = regia_test_utils::unique_temp_dir("kib_engine_archive_mismatch");
    let tools_bad_ver = build_test_tar_gz(&[
        ("regia-tools/bin/regia", b"#!/bin/sh\necho bad\n", 0o755),
        ("regia-tools/bin/VERSION", b"0.0.1-wrong", 0o644),
    ]);
    let index_bad = format!(
        "{}{}",
        index_line(&source_name, &source_bytes),
        index_line(&tools_linux, &tools_bad_ver),
    );
    std::fs::write(served_bad.join(&source_name), &source_bytes).expect("write source");
    std::fs::write(served_bad.join(&tools_linux), &tools_bad_ver).expect("write bad tools");
    std::fs::write(served_bad.join(steps::RELEASE_INDEX), &index_bad).expect("write bad index");

    let fake_rb = Fake::ready_linux("kib_archive_rollback").var(
        steps::RELEASE_BASE_URL_ENV,
        &format!("file://{}", served_bad.display()),
    );
    let rb_engine = fake_rb
        .home()
        .join(format!(".local/share/regia/engine-{version}"));
    let (code, out) = setup(
        &fake_rb,
        &[
            "run",
            "--steps",
            "engine_archive",
            "--yes",
            "--json",
            "--answer",
            "install_from=release",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("engine_version_mismatch"), "{out}");
    assert!(
        !rb_engine.join("crates/regia/Cargo.toml").exists(),
        "rollback must not leave partial engine source behind after tools version mismatch"
    );
    assert!(
        !rb_engine.join("bin/regia").exists(),
        "rollback must not leave mismatched bin/regia behind"
    );

    // 3. Existing install preserved on failed upgrade: existing bin/regia stays intact when
    // replacement tools archive fails validation.
    let fake_existing = Fake::ready_linux("kib_archive_existing").var(
        steps::RELEASE_BASE_URL_ENV,
        &format!("file://{}", served_bad.display()),
    );
    let existing_engine = fake_existing
        .home()
        .join(format!(".local/share/regia/engine-{version}"));
    std::fs::create_dir_all(existing_engine.join("crates/regia")).expect("mkdir crates");
    std::fs::create_dir_all(existing_engine.join("bin")).expect("mkdir bin");
    std::fs::write(
        existing_engine.join("crates/regia/Cargo.toml"),
        "[package]\nname = \"regia\"\n",
    )
    .expect("write cargo");
    std::fs::write(existing_engine.join("bin/regia"), b"original-binary").expect("write orig bin");
    std::fs::write(existing_engine.join("bin/VERSION"), b"0.0.0-old").expect("write old ver");
    let (code, out) = setup(
        &fake_existing,
        &[
            "run",
            "--steps",
            "engine_archive",
            "--yes",
            "--json",
            "--answer",
            "install_from=release",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("engine_version_mismatch"), "{out}");
    assert_eq!(
        std::fs::read(existing_engine.join("bin/regia")).expect("read orig"),
        b"original-binary",
        "failed upgrade must roll back and preserve the existing engine binary"
    );

    let _ = std::fs::remove_dir_all(&served);
    let _ = std::fs::remove_dir_all(&served_bad);
}

#[test]
fn kib_setup_install_automation_android_and_zig_toolchains_install_and_rollback() {
    let mirror = regia_test_utils::unique_temp_dir("kib_toolchain_mirror");
    let write_artifact = |name: &str, bytes: &[u8]| {
        std::fs::write(mirror.join(name), bytes).expect("write artifact");
        let sum = sha256_hex_bytes(bytes);
        std::fs::write(mirror.join(format!("{name}.sha256")), format!("{sum}  {name}\n"))
            .expect("write sha256");
    };

    let cmdline_zip = build_test_zip(&[
        ("cmdline-tools/bin/sdkmanager", b"#!/bin/sh\n"),
        ("cmdline-tools/source.properties", b"Pkg.Revision=12.0\n"),
    ]);
    let jdk_tar = build_test_tar_gz(&[("jdk-21.0.5/bin/java", b"#!/bin/sh\n", 0o755)]);
    let gradle_zip = build_test_zip(&[("gradle-8.10.2/bin/gradle", b"#!/bin/sh\n")]);
    let zig_tar = build_test_tar_gz(&[("zig-linux-x86_64-0.14.1/zig", b"#!/bin/sh\n", 0o755)]);

    write_artifact("commandlinetools-linux-11076708_latest.zip", &cmdline_zip);
    write_artifact("temurin-jdk-21-linux-x86_64.tar.gz", &jdk_tar);
    write_artifact("gradle-8.10.2-bin.zip", &gradle_zip);
    write_artifact("zig-linux-x86_64-0.14.1.tar.gz", &zig_tar);

    let fake = Fake::ready_linux("kib_toolchains").var(
        "REGIA_TOOLCHAIN_BASE_URL",
        &format!("file://{}", mirror.display()),
    );
    fake.engine();

    // Plan with android + deck targets must NOT mark android_sdk/jdk/gradle/deck as setup_step_manual.
    let plan = plan_doc(&fake, &["--answer", "targets=android,deck"]);
    for id in ["android_sdk", "jdk", "gradle", "deck"] {
        assert_eq!(row(&plan, id)["state"], "todo", "{id} should be todo");
        assert_ne!(
            row(&plan, id).get("code").and_then(Value::as_str),
            Some("setup_step_manual"),
            "{id} must be automated, not setup_step_manual: {}",
            row(&plan, id)
        );
    }

    // Run all Android + Deck steps in one automated invocation.
    let (code, out) = setup(
        &fake,
        &[
            "run",
            "--steps",
            "android_sdk,platform_tools,android_ndk,jdk,gradle,deck",
            "--yes",
            "--json",
            "--answer",
            "targets=android,deck",
        ],
    );
    assert_eq!(code, EXIT_OK, "automated toolchain install failed: {out}");

    let sdk_mgr = fake
        .home()
        .join("Android")
        .join("Sdk")
        .join("cmdline-tools")
        .join("latest")
        .join("bin")
        .join("sdkmanager");
    assert!(sdk_mgr.is_file(), "sdkmanager unpacked at {}", sdk_mgr.display());
    let tools_root = fake.home().join(".local/share/regia/tools");
    assert!(tools_root.join("jdk/bin/java").is_file(), "jdk unpacked");
    assert!(tools_root.join("gradle/bin/gradle").is_file(), "gradle unpacked");
    assert!(tools_root.join("zig/zig").is_file(), "zig unpacked");

    let actions = fake.actions();
    assert!(
        actions
            .iter()
            .any(|c| Path::new(&c.program) == sdk_mgr && c.args.iter().any(|a| a == "platform-tools")),
        "platform_tools must run the newly installed sdkmanager: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|c| Path::new(&c.program) == sdk_mgr
                && c.args.iter().any(|a| a == steps::ANDROID_NDK_PACKAGE)),
        "android_ndk must run the newly installed sdkmanager: {actions:?}"
    );

    let state = SetupState::load(&fake.config_dir()).expect("state");
    for kind in [
        "android_sdk",
        "android_package",
        "jdk",
        "gradle",
        "zig",
        "cargo_tool",
    ] {
        assert!(
            state.installed.iter().any(|i| i.kind == kind),
            "expected installed kind `{kind}` in {:?}",
            state.installed
        );
    }

    // Re-planning marks android_sdk, jdk, and gradle as done.
    let plan2 = plan_doc(&fake, &["--answer", "targets=android,deck"]);
    assert_eq!(row(&plan2, "android_sdk")["state"], "done");
    assert_eq!(row(&plan2, "jdk")["state"], "done");
    assert_eq!(row(&plan2, "gradle")["state"], "done");

    // Hash mismatch refusal + rollback: tampered sha256 leaves tool dir absent.
    let bad_mirror = regia_test_utils::unique_temp_dir("kib_toolchain_bad_hash");
    std::fs::write(bad_mirror.join("gradle-8.10.2-bin.zip"), &gradle_zip).expect("write");
    std::fs::write(
        bad_mirror.join("gradle-8.10.2-bin.zip.sha256"),
        format!("{}  gradle-8.10.2-bin.zip\n", "0".repeat(64)),
    )
    .expect("write bad sha");
    let fake_bad = Fake::ready_linux("kib_toolchain_hash_fail").var(
        "REGIA_TOOLCHAIN_BASE_URL",
        &format!("file://{}", bad_mirror.display()),
    );
    fake_bad.engine();
    let (code, out) = setup(
        &fake_bad,
        &[
            "run",
            "--steps",
            "gradle",
            "--yes",
            "--json",
            "--answer",
            "targets=android",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("download_hash_mismatch"), "{out}");
    assert!(
        !fake_bad.home().join(".local/share/regia/tools/gradle").exists(),
        "failed hash check must not leave partial gradle dir behind"
    );

    let _ = std::fs::remove_dir_all(&mirror);
    let _ = std::fs::remove_dir_all(&bad_mirror);
}

#[test]
fn kib_setup_install_automation_uninstall_plan_execute_and_protections() {
    let fake = Fake::ready_linux("kib_uninstall")
        .var("SHELL", "/bin/bash")
        .var("XDG_CACHE_HOME", "");
    let engine = fake.engine();
    let bashrc = fake.home().join(".bashrc");
    let existing_rc = "# user profile line\nexport FOO=bar\n";
    std::fs::write(&bashrc, existing_rc).expect("write .bashrc");

    // Pre-existing user SDK that setup did NOT install: must never appear in uninstall plan or be deleted.
    let user_sdk = fake.home().join("my-existing-sdk");
    std::fs::create_dir_all(&user_sdk).expect("mkdir user sdk");
    std::fs::write(user_sdk.join("keep.txt"), b"do not touch").expect("write keep");

    // Pre-existing project with sibling MCP server.
    let project = fake.home().join("RegiaProjects").join("my_game");
    std::fs::create_dir_all(&project).expect("mkdir project");
    std::fs::write(project.join("Regia.toml"), "[project]\n").expect("write Regia.toml");
    let sibling = "    \"other\": { \"command\": \"other-mcp\", \"args\": [] }";
    let original_mcp = format!("{{\n  \"mcpServers\": {{\n{sibling}\n  }}\n}}\n");
    std::fs::write(project.join(".mcp.json"), &original_mcp).expect("write .mcp.json");

    // Run path + connect steps, and seed state with setup-installed engine_dir, tools, rustup, cache, prefs.
    let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let proj_str = project.display().to_string();
    // Use the first documented project-scope MCP client and its interactive assistant mode.
    let (code, out) = setup(
        &fake,
        &[
            "connect",
            "--project",
            &proj_str,
            "--client",
            super::answers::CLIENTS[0],
            "--mode",
            super::answers::MODES[1],
            "--yes",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "{out}");

    let cache_dir = fake.home().join(".cache/regia");
    std::fs::create_dir_all(&cache_dir).expect("mkdir cache");
    std::fs::write(cache_dir.join("pipelines.bin"), b"cached-data").expect("write cache");
    let prefs_path = fake.config_dir().join("editor_prefs.ron");
    std::fs::write(&prefs_path, "(format_version: 1, values: {})\n").expect("write prefs");

    let managed_jdk = fake.home().join(".local/share/regia/tools/jdk");
    std::fs::create_dir_all(managed_jdk.join("bin")).expect("mkdir jdk");
    std::fs::write(managed_jdk.join("bin/java"), b"fake-java").expect("write java");

    let mut state = SetupState::load(&fake.config_dir()).expect("load state");
    state.installed("engine_dir", "engine_archive", Some(&engine), Some("0.9.0"));
    state.installed("jdk", "jdk", Some(&managed_jdk), Some("21"));
    state.installed(
        "rustup",
        "rust_toolchain",
        Some(&fake.home().join(".cargo")),
        None,
    );
    state.installed("toolchain", "rust_toolchain", None, Some("1.99.0"));
    state.installed(
        "rust_target",
        "android_targets",
        None,
        Some("aarch64-linux-android"),
    );
    state.installed("cargo_tool", "cargo_ndk", None, Some("cargo-ndk"));
    state.save(&fake.config_dir()).expect("save state");

    // 1. Plan must parse, exit 0, list removable items, list projects_dir as kept, and rustup as info.
    let (code, plan_out) =
        try_setup(&fake, &["uninstall", "--plan", "--json"]).expect("uninstall subcommand must exist");
    assert_eq!(code, EXIT_OK, "{plan_out}");
    let plan: Value = serde_json::from_str(&plan_out).expect("uninstall plan json");
    assert_eq!(plan["kind"], "regia_setup_uninstall_plan");
    let items = plan["items"].as_array().expect("items array");
    let item_ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
    for expected in [
        "engine_dir",
        "profile_line",
        "editor_prefs",
        "cache",
        "mcp_entry",
        "jdk",
        "toolchain:1.99.0",
        "rust_target:aarch64-linux-android",
        "cargo_tool:cargo-ndk",
    ] {
        assert!(
            item_ids.contains(&expected),
            "uninstall plan missing `{expected}` in {item_ids:?}"
        );
    }
    assert!(
        !plan_out.contains("my-existing-sdk"),
        "uninstall plan must never list a pre-existing user SDK not in state: {plan_out}"
    );
    let kept = plan["kept"].as_array().expect("kept array");
    assert!(
        kept.iter().any(|k| k["id"] == "projects_dir"
            && k["reason"]
                .as_str()
                .is_some_and(|r| r.contains("kept: your projects"))),
        "uninstall plan must list projects_dir as kept: {kept:?}"
    );
    let info = plan["info"].as_array().expect("info array");
    assert!(
        info.iter()
            .any(|i| i["id"] == "rustup" && i["command"] == "rustup self uninstall"),
        "uninstall plan must print rustup self uninstall as info when setup installed rustup: {info:?}"
    );

    // 2. Refusals: missing --yes, protected projects_dir / rustup, unknown item.
    let (code, out) = try_setup(&fake, &["uninstall", "--items", "engine_dir", "--json"]).expect("parse");
    assert_eq!(code, EXIT_NEEDS_USER, "{out}");
    assert!(engine.is_dir(), "engine_dir must remain untouched without --yes");

    let (code, out) = try_setup(
        &fake,
        &["uninstall", "--items", "projects_dir", "--yes", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("uninstall_item_protected"), "{out}");
    assert!(project.join("Regia.toml").is_file(), "projects are never removed");

    let (code, out) =
        try_setup(&fake, &["uninstall", "--items", "rustup", "--yes", "--json"]).expect("parse");
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("uninstall_item_protected"), "{out}");

    let (code, out) = try_setup(
        &fake,
        &["uninstall", "--items", "does_not_exist", "--yes", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("uninstall_item_unknown"), "{out}");

    // 3. Execute removal of all removable items.
    let all_ids = item_ids.join(",");
    let (code, out) =
        try_setup(&fake, &["uninstall", "--items", &all_ids, "--yes", "--json"]).expect("parse");
    assert_eq!(code, EXIT_OK, "uninstall failed: {out}");

    assert!(!engine.exists(), "engine_dir removed");
    assert!(!prefs_path.exists(), "editor_prefs removed");
    assert!(!cache_dir.exists(), "cache removed");
    assert!(!managed_jdk.exists(), "managed jdk removed");
    assert_eq!(
        std::fs::read_to_string(&bashrc).expect("read .bashrc"),
        existing_rc,
        "only setup's PATH line removed from .bashrc"
    );
    assert_eq!(
        std::fs::read_to_string(project.join(".mcp.json")).expect("read .mcp.json"),
        original_mcp,
        "only regia MCP entry removed, sibling preserved verbatim"
    );
    assert!(project.join("Regia.toml").is_file(), "project preserved");
    assert!(
        user_sdk.join("keep.txt").is_file(),
        "pre-existing user SDK untouched"
    );

    let actions = fake.actions();
    assert!(
        actions
            .iter()
            .any(|c| c.line().contains("rustup toolchain uninstall 1.99.0")),
        "expected rustup toolchain uninstall: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|c| c.line().contains("rustup target remove") && c.line().contains("aarch64-linux-android")),
        "expected rustup target remove: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|c| c.line().contains("cargo uninstall cargo-ndk")),
        "expected cargo uninstall: {actions:?}"
    );

    // 4. Re-planning after full uninstall shows 0 removable items.
    let (code, plan2_out) = try_setup(&fake, &["uninstall", "--plan", "--json"]).expect("parse");
    assert_eq!(code, EXIT_OK, "{plan2_out}");
    let plan2: Value = serde_json::from_str(&plan2_out).expect("plan2 json");
    assert_eq!(plan2["totals"]["removable_items"], 0, "{plan2}");
}

#[test]
fn kib_setup_install_automation_windows_path_fresh_existing_and_uninstall() {
    let mut fake = Fake::new("kib_win_path_uninstall", "windows");
    let engine = fake.engine();
    let bin_dir = engine.join("target").join("release");
    let get_cmd = "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('Path', 'User')\"";
    let pre_existing = r"C:\Users\dev\bin;C:\Tools\bin";
    fake.tools.insert(get_cmd.to_string(), pre_existing.to_string());

    // Fresh Windows PATH write adds engine bin dir while preserving pre-existing entries.
    let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let after_add = fake
        .actions()
        .iter()
        .rev()
        .find(|c| c.program == "powershell")
        .and_then(|c| c.env.iter().find(|(k, _)| k == "REGIA_SETUP_NEW_PATH"))
        .map(|(_, v)| v.clone())
        .expect("REGIA_SETUP_NEW_PATH on install");
    assert!(after_add.contains(&bin_dir.display().to_string()), "{after_add}");
    assert!(after_add.contains(pre_existing), "{after_add}");

    // Update fake probe to reflect persisted user Path and uninstall windows_user_path.
    fake.tools.insert(get_cmd.to_string(), after_add);
    let (code, plan_out) =
        try_setup(&fake, &["uninstall", "--plan", "--json"]).expect("uninstall must exist");
    assert_eq!(code, EXIT_OK, "{plan_out}");
    assert!(plan_out.contains("windows_user_path"), "{plan_out}");

    let (code, out) = try_setup(
        &fake,
        &["uninstall", "--items", "windows_user_path", "--yes", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_OK, "{out}");
    let after_rm = fake
        .actions()
        .iter()
        .rev()
        .find(|c| c.program == "powershell")
        .and_then(|c| c.env.iter().find(|(k, _)| k == "REGIA_SETUP_NEW_PATH"))
        .map(|(_, v)| v.clone())
        .expect("REGIA_SETUP_NEW_PATH on uninstall");
    assert_eq!(
        after_rm, pre_existing,
        "Windows Path uninstall must remove only setup's entries and keep user entries verbatim"
    );
}

#[test]
fn a_windows_path_with_empty_or_spaced_entries_comes_back_unchanged() {
    let get_cmd = "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('Path', 'User')\"";
    let written = |fake: &Fake| {
        fake.actions()
            .iter()
            .rev()
            .find(|c| c.program == "powershell")
            .and_then(|c| c.env.iter().find(|(k, _)| k == "REGIA_SETUP_NEW_PATH"))
            .map(|(_, v)| v.clone())
            .expect("the Path was written")
    };
    for (tag, before) in [
        ("inner", r"C:\Tools;;C:\Windows"),
        ("leading", r";C:\Tools"),
        ("space", r"C:\Tools; C:\Windows"),
    ] {
        let mut fake = Fake::new(&format!("win_path_kept_{tag}"), "windows");
        fake.engine();
        fake.tools.insert(get_cmd.to_string(), before.to_string());
        let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
        assert_eq!(code, EXIT_OK, "{out}");
        let added = written(&fake);
        assert!(added.ends_with(&format!(";{before}")), "{added}");
        fake.tools.insert(get_cmd.to_string(), added);
        let (code, out) = try_setup(
            &fake,
            &["uninstall", "--items", "windows_user_path", "--yes", "--json"],
        )
        .expect("parse");
        assert_eq!(code, EXIT_OK, "{out}");
        assert_eq!(written(&fake), before);
    }
}

#[test]
fn kib_setup_install_automation_edge_cases_windows_toolchains_rollback_fish_and_mcp_refusal() {
    // 1. Windows automated Android SDK, JDK, Gradle install + rollback on missing binary / traversal.
    let mirror = regia_test_utils::unique_temp_dir("kib_win_toolchains_mirror");
    let write_art = |name: &str, bytes: &[u8]| {
        std::fs::write(mirror.join(name), bytes).expect("write");
        let sum = sha256_hex_bytes(bytes);
        std::fs::write(mirror.join(format!("{name}.sha256")), format!("{sum}  {name}\n")).expect("write sha");
    };
    let win_sdk = build_test_zip(&[("cmdline-tools/bin/sdkmanager.bat", b"@echo off\r\n")]);
    let win_jdk = build_test_zip(&[("jdk-21/bin/java.exe", b"MZ")]);
    let win_gradle = build_test_zip(&[("gradle-8.10.2/bin/gradle.bat", b"@echo off\r\n")]);
    write_art("commandlinetools-win-11076708_latest.zip", &win_sdk);
    write_art("temurin-jdk-21-windows-x86_64.zip", &win_jdk);
    write_art("gradle-8.10.2-bin.zip", &win_gradle);

    let fake_w = Fake::new("kib_win_toolchains", "windows").var(
        "REGIA_TOOLCHAIN_BASE_URL",
        &format!("file://{}", mirror.display()),
    );
    fake_w.engine();
    let (code, out) = setup(
        &fake_w,
        &[
            "run",
            "--steps",
            "android_sdk,platform_tools,jdk,gradle",
            "--yes",
            "--json",
            "--answer",
            "targets=android",
        ],
    );
    assert_eq!(code, EXIT_OK, "Windows toolchain automation failed: {out}");
    let win_sdk_dir = fake_w
        .home()
        .join("AppData/Local/Android/Sdk/cmdline-tools/latest");
    assert!(win_sdk_dir.join("bin/sdkmanager.bat").is_file());
    let win_tools = fake_w.home().join("AppData/Local/Regia/tools");
    assert!(win_tools.join("jdk/bin/java.exe").is_file());
    assert!(win_tools.join("gradle/bin/gradle.bat").is_file());

    // Uninstall android_package + android_sdk together: sdkmanager --uninstall runs BEFORE android_sdk dir removal.
    let (code, out) = try_setup(
        &fake_w,
        &[
            "uninstall",
            "--items",
            "android_sdk,android_package:platform-tools,jdk,gradle",
            "--yes",
            "--json",
        ],
    )
    .expect("parse");
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(!win_sdk_dir.exists(), "android_sdk dir removed");
    assert!(!win_tools.join("jdk").exists(), "win jdk removed");
    assert!(!win_tools.join("gradle").exists(), "win gradle removed");
    assert!(
        fake_w.actions().iter().any(
            |c| c.args.iter().any(|a| a == "--uninstall") && c.args.iter().any(|a| a == "platform-tools")
        ),
        "android_package uninstall must invoke sdkmanager --uninstall before removing android_sdk"
    );

    // 2. Rollback on archive missing expected binary (valid SHA-256, wrong layout).
    let bad_layout = regia_test_utils::unique_temp_dir("kib_bad_layout");
    let incomplete_zip = build_test_zip(&[("gradle-8.10.2/README.txt", b"no bin here")]);
    let bad_sum = sha256_hex_bytes(&incomplete_zip);
    std::fs::write(bad_layout.join("gradle-8.10.2-bin.zip"), &incomplete_zip).expect("write");
    std::fs::write(
        bad_layout.join("gradle-8.10.2-bin.zip.sha256"),
        format!("{bad_sum}  gradle-8.10.2-bin.zip\n"),
    )
    .expect("write sha");
    let fake_bad = Fake::ready_linux("kib_missing_bin_rb").var(
        "REGIA_TOOLCHAIN_BASE_URL",
        &format!("file://{}", bad_layout.display()),
    );
    fake_bad.engine();
    let (code, out) = setup(
        &fake_bad,
        &[
            "run",
            "--steps",
            "gradle",
            "--yes",
            "--json",
            "--answer",
            "targets=android",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("setup_step_failed"), "{out}");
    assert!(
        !fake_bad.home().join(".local/share/regia/tools/gradle").exists(),
        "rollback must leave gradle dir absent when expected binary is missing"
    );

    // 3. Fish drop-in file deleted when empty on uninstall; --plan + --items refused; malformed
    // .mcp.json refused without modifying bytes.
    let fake_fish = Fake::ready_linux("kib_fish_and_refusals").var("SHELL", "/usr/bin/fish");
    fake_fish.engine();
    let (code, out) = setup(&fake_fish, &["run", "--steps", "path", "--yes", "--json"]);
    assert_eq!(code, EXIT_OK, "{out}");
    let fish_file = fake_fish.home().join(".config/fish/conf.d/regia.fish");
    assert!(fish_file.is_file(), "fish drop-in created");

    let (code, out) = try_setup(
        &fake_fish,
        &["uninstall", "--plan", "--items", "profile_line", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_USAGE, "{out}");
    assert!(out.contains("setup_usage"), "{out}");

    let (code, out) = try_setup(
        &fake_fish,
        &["uninstall", "--items", "profile_line", "--yes", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(!fish_file.exists(), "empty fish drop-in deleted on uninstall");

    let bad_mcp = fake_fish.home().join("RegiaProjects/broken/.mcp.json");
    std::fs::create_dir_all(bad_mcp.parent().expect("parent")).expect("mkdir");
    std::fs::write(&bad_mcp, "{ not valid json").expect("write broken");
    let mut state = SetupState::load(&fake_fish.config_dir()).expect("state");
    state.installed("mcp_entry", "connect", Some(&bad_mcp), Some("regia"));
    state.save(&fake_fish.config_dir()).expect("save");
    let (code, out) = try_setup(
        &fake_fish,
        &["uninstall", "--items", "mcp_entry", "--yes", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("connect_config_unparsable"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&bad_mcp).expect("read"),
        "{ not valid json",
        "malformed .mcp.json must stay byte-identical on uninstall refusal"
    );

    let _ = std::fs::remove_dir_all(&mirror);
    let _ = std::fs::remove_dir_all(&bad_layout);
}

fn answers_for(fake: &Fake) -> super::answers::Answers {
    super::answers::Answers {
        install_from: "source".into(),
        engine_dir: fake.root.join("engine"),
        targets: vec!["desktop".into()],
        mode: "local".into(),
        client: None,
        template: "first_person".into(),
        projects_dir: fake.home().join("RegiaProjects"),
        project_name: "game".into(),
        running_engine: None,
        release_index: None,
        build_jobs: 1,
        verify_attempts: 1,
    }
}

#[test]
fn kib_setup_install_automation_windows_path_read_failure_does_not_replace_user_path() {
    let get_cmd = "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('Path', 'User')\"";
    let fake = Fake::new("kib_win_path_read_fail", "windows");
    fake.engine();
    // No Get probe: a failed read must not be treated as an empty Path.
    let (code, out) = setup(&fake, &["run", "--steps", "path", "--yes", "--json"]);
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("setup_step_failed"), "{out}");
    assert!(out.contains("cannot read the Windows user Path"), "{out}");
    assert!(
        fake.actions()
            .iter()
            .all(|c| c.env.iter().all(|(k, _)| k != "REGIA_SETUP_NEW_PATH")),
        "a failed Path read must not call SetEnvironmentVariable: {:?}",
        fake.actions()
    );
    let state = SetupState::load(&fake.config_dir()).expect("state");
    assert!(
        state.installed.iter().all(|i| i.kind != "windows_user_path"),
        "failed Path read must not record a Path write: {:?}",
        state.installed
    );

    let seeded = Fake::new("kib_win_path_uninstall_read_fail", "windows");
    seeded.engine();
    let mut state = SetupState::load(&seeded.config_dir()).expect("state");
    state.installed("windows_user_path", "path", None, Some(r"C:\Regia\bin"));
    state.save(&seeded.config_dir()).expect("save");
    let (code, out) = try_setup(
        &seeded,
        &["uninstall", "--items", "windows_user_path", "--yes", "--json"],
    )
    .expect("parse");
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("cannot read the Windows user Path"), "{out}");
    assert!(
        seeded
            .actions()
            .iter()
            .all(|c| c.env.iter().all(|(k, _)| k != "REGIA_SETUP_NEW_PATH")),
        "uninstall must not write Path when the read fails: {:?}",
        seeded.actions()
    );
    let kept = SetupState::load(&seeded.config_dir()).expect("state");
    assert!(
        kept.installed.iter().any(|i| i.kind == "windows_user_path"),
        "state entry stays when the Path read fails: {:?}",
        kept.installed
    );
    assert!(
        !seeded.tools.contains_key(get_cmd),
        "this case must not register a successful Get"
    );
}

#[test]
fn kib_setup_install_automation_uninstall_refuses_volume_root_child() {
    let fake = Fake::ready_linux("kib_root_child");
    let answers = answers_for(&fake);
    assert!(super::uninstall::is_unsafe_delete_target(
        &fake,
        &answers,
        Path::new("/")
    ));
    assert!(super::uninstall::is_unsafe_delete_target(
        &fake,
        &answers,
        Path::new("/usr")
    ));
    assert!(super::uninstall::is_unsafe_delete_target(
        &fake,
        &answers,
        Path::new("/tmp")
    ));
    assert!(super::uninstall::is_unsafe_delete_target(
        &fake,
        &answers,
        Path::new("/usr/local/../bin")
    ));
    let deep = fake.home().join(".local/share/regia/tools/jdk");
    assert!(!super::uninstall::is_unsafe_delete_target(&fake, &answers, &deep));
    assert!(super::uninstall::is_unsafe_delete_target(
        &fake,
        &answers,
        Path::new("rel")
    ));
    // A relative path depends on the working folder, however deep it is.
    assert!(super::uninstall::is_unsafe_delete_target(
        &fake,
        &answers,
        Path::new("rel/child")
    ));
    #[cfg(windows)]
    {
        assert!(super::uninstall::is_unsafe_delete_target(
            &fake,
            &answers,
            Path::new(r"C:\")
        ));
        assert!(super::uninstall::is_unsafe_delete_target(
            &fake,
            &answers,
            Path::new(r"C:\Windows")
        ));
        assert!(!super::uninstall::is_unsafe_delete_target(
            &fake,
            &answers,
            Path::new(r"C:\Users\dev\tools")
        ));
    }
}

#[test]
fn kib_setup_install_automation_android_package_uninstall_needs_sdkmanager() {
    let fake = Fake::ready_linux("kib_android_pkg_no_sdkmanager");
    let sdk = fake.home().join("Android/Sdk");
    std::fs::create_dir_all(&sdk).expect("sdk dir");
    let mut state = SetupState::load(&fake.config_dir()).expect("state");
    state.installed(
        "android_package",
        "platform_tools",
        Some(&sdk),
        Some("platform-tools"),
    );
    state.save(&fake.config_dir()).expect("save");

    let (code, out) = try_setup(
        &fake,
        &[
            "uninstall",
            "--items",
            "android_package:platform-tools",
            "--yes",
            "--json",
        ],
    )
    .expect("parse");
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("setup_step_failed"), "{out}");
    assert!(out.contains("sdkmanager is not installed"), "{out}");
    let kept = SetupState::load(&fake.config_dir()).expect("state");
    assert!(
        kept.installed
            .iter()
            .any(|i| i.kind == "android_package" && i.value.as_deref() == Some("platform-tools")),
        "package entry stays when sdkmanager is missing: {:?}",
        kept.installed
    );
    assert!(sdk.is_dir(), "sdk directory stays");

    let gone = Fake::ready_linux("kib_android_pkg_sdk_gone");
    let missing = gone.home().join("Android/Sdk-gone");
    let mut state = SetupState::load(&gone.config_dir()).expect("state");
    state.installed(
        "android_package",
        "platform_tools",
        Some(&missing),
        Some("platform-tools"),
    );
    state.save(&gone.config_dir()).expect("save");
    let (code, out) = try_setup(
        &gone,
        &[
            "uninstall",
            "--items",
            "android_package:platform-tools",
            "--yes",
            "--json",
        ],
    )
    .expect("parse");
    assert_eq!(code, EXIT_OK, "{out}");
    let cleared = SetupState::load(&gone.config_dir()).expect("state");
    assert!(
        cleared.installed.iter().all(|i| i.kind != "android_package"),
        "a package whose SDK directory is already gone is dropped: {:?}",
        cleared.installed
    );
}

#[test]
fn kib_setup_install_automation_android_default_needs_sha256_before_download() {
    let fake = Fake::ready_linux("kib_android_no_sha");
    fake.engine();
    let (code, out) = setup(
        &fake,
        &[
            "run",
            "--steps",
            "android_sdk",
            "--yes",
            "--json",
            "--answer",
            "targets=android",
        ],
    );
    assert_eq!(code, EXIT_FAILED, "{out}");
    assert!(out.contains("download_failed"), "{out}");
    assert!(out.contains("REGIA_ANDROID_SDK_SHA256"), "{out}");
    assert_eq!(
        fake.count("curl"),
        0,
        "the Google archive must not be fetched before a SHA-256 is known"
    );
    assert!(
        !fake.home().join("Android/Sdk/cmdline-tools").exists(),
        "no SDK tree is written when the digest is missing"
    );
}

#[test]
fn kib_setup_install_automation_adoptium_asset_and_zig_index_parse_vendor_archives() {
    let asset = r#"[
      {
        "binary": {
          "package": {
            "name": "OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz",
            "link": "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz",
            "checksum": "BB8A93F9AE6E7A693B2B721E85DBEFF26AE1A77447985A8D7AFCDD9C7CF6222E"
          }
        }
      }
    ]"#;
    let (link, sha, name) = steps::parse_adoptium_asset(asset).expect("adoptium asset");
    assert!(link.ends_with("OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz"));
    assert_eq!(name, "OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz");
    assert_eq!(
        sha,
        "bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e"
    );
    assert!(steps::parse_adoptium_asset(
        r#"[{"binary":{"package":{"name":"eclipse","link":"https://example.invalid/eclipse","checksum":"aa"}}}]"#
    )
    .is_none());
    for name in [
        "../x.tar.gz",
        "foo/x.tar.gz",
        "/tmp/x.tar.gz",
        r"..\x.zip",
        "C:x.zip",
    ] {
        let doc = asset.replace(
            r#""name": "OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz""#,
            &format!(r#""name": {}"#, serde_json::Value::from(name)),
        );
        assert!(steps::parse_adoptium_asset(&doc).is_none(), "{name}");
    }
    let eclipse = "https://api.adoptium.net/v3/binary/latest/21/ga/linux/x64/jdk/hotspot/normal/eclipse";
    assert_eq!(
        steps::local_archive_file_name(eclipse, "temurin-jdk-21-linux-x86_64.tar.gz"),
        "temurin-jdk-21-linux-x86_64.tar.gz"
    );

    let index = r#"{
      "0.14.1": {
        "linux-x86_64": {
          "tarball": "https://ziglang.org/download/0.14.1/zig-linux-x86_64-0.14.1.tar.xz",
          "shasum": "0000000000000000000000000000000000000000000000000000000000000000"
        },
        "x86_64-linux": {
          "tarball": "https://ziglang.org/download/0.14.1/zig-x86_64-linux-0.14.1.tar.xz",
          "shasum": "24aeeec8af16c381934a6cd7d95c807a8cb2cf7df9fa40d359aa884195c4716c"
        }
      }
    }"#;
    let (url, zig_sha) = steps::parse_zig_index(index, "0.14.1", "x86_64-linux").expect("zig index");
    assert_eq!(
        url,
        "https://ziglang.org/download/0.14.1/zig-x86_64-linux-0.14.1.tar.xz"
    );
    assert_eq!(
        zig_sha,
        "24aeeec8af16c381934a6cd7d95c807a8cb2cf7df9fa40d359aa884195c4716c"
    );
    assert!(steps::parse_zig_index(index, "0.14.1", "linux-x86_64").is_some());
    assert_ne!(
        steps::parse_zig_index(index, "0.14.1", "linux-x86_64")
            .expect("swapped key is a different object")
            .0,
        url
    );
    assert!(steps::parse_zig_index(index, "0.14.1", "aarch64-linux").is_none());
}

#[test]
fn kib_setup_install_automation_windows_path_command_keeps_quotes_as_data() {
    use base64::Engine as _;

    let cmd =
        steps::windows_path_command(&[PathBuf::from(r"C:\O'Brien\bin"), PathBuf::from("C:\\a\"b\\bin")]);
    assert!(cmd.starts_with("powershell -NoProfile -EncodedCommand "), "{cmd}");
    assert!(
        !cmd.contains('\'') && !cmd.contains('"') && !cmd.contains("O'Brien"),
        "the paste line must not carry the directory as PowerShell source: {cmd}"
    );
    let encoded = cmd
        .strip_prefix("powershell -NoProfile -EncodedCommand ")
        .expect("prefix");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("encoded command is standard base64");
    let (pairs, rest) = bytes.as_chunks::<2>();
    assert!(rest.is_empty(), "UTF-16LE");
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    let script = String::from_utf16(&units).expect("utf-16 script");
    // `'` is doubled inside the PowerShell literal. `"` stays one character; encoding keeps it
    // out of the paste line.
    assert!(script.contains(r"'C:\O''Brien\bin;"), "{script}");
    assert!(script.contains("C:\\a\"b\\bin;'"), "{script}");
    assert!(script.contains("[Environment]::SetEnvironmentVariable('Path', "));
    assert!(script.contains("[Environment]::GetEnvironmentVariable('Path', 'User')"));
}
