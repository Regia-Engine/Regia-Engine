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
    /// `wait_background` calls, and the background children they stopped.
    stops: Cell<usize>,
    stopped_running: Cell<usize>,
}

impl Fake {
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
    fn config_dir(&self) -> PathBuf {
        self.root.join("config/regia")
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
        doc["answers"]["engine_dir"],
        fake.home()
            .join(format!(".local/share/regia/engine-{version}"))
            .display()
            .to_string()
    );
    assert_eq!(
        doc["answers"]["projects_dir"],
        fake.home().join("RegiaProjects").display().to_string()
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
        doc["answers"]["projects_dir"],
        fake.home().join("Games").display().to_string()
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
        get(&mac)["answers"]["engine_dir"],
        mac.home()
            .join(format!("Regia/engine-{version}"))
            .display()
            .to_string()
    );
    let win = Fake::new("answers_win", "windows");
    assert_eq!(
        get(&win)["answers"]["engine_dir"],
        win.home()
            .join("AppData")
            .join("Local")
            .join("Regia")
            .join(format!("e{version}"))
            .display()
            .to_string()
    );
    assert_eq!(
        get(&win)["answers"]["projects_dir"],
        win.home().join("RegiaProjects").display().to_string()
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
        assert_eq!(
            text.lines().filter(|l| l.contains(steps::PROFILE_MARKER)).count(),
            1,
            "{text}"
        );
        assert!(
            text.contains(&engine.join("target/release").display().to_string()),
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
    assert_eq!(system.config_dir(), regia_core::user_config::user_config_dir());
    assert_eq!(
        SetupState::path_in(&system.config_dir())
            .file_name()
            .and_then(|n| n.to_str()),
        Some("setup-state.json")
    );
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
