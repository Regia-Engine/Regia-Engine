// SPDX-License-Identifier: MPL-2.0
//! Help ▸ Copy system information and Help ▸ Report a bug… (`book/agents/editor-menus.md`,
//! ADR-13553).
//!
//! Copy system information puts the editor version, git revision, build profile, GPU adapter
//! (name, backend, driver), OS and version, CPU architecture and display scale (the window's
//! native pixels per point and the UI-scale preference) on the clipboard, and posts a
//! notification. `editor.system_info` answers the same fields and the same text.
//!
//! Report a bug… writes a Markdown report on this machine — a template to fill in, the system
//! information and the newest lines of the engine log ring (`regia_core::log::ring`) — and opens
//! it in the OS viewer. Nothing is sent: the user reads the file, removes what they want, and
//! attaches it wherever they report the bug. `editor.bug_report` writes the same file (or answers
//! its text with `dry_run`).
//!
//! All of this text is made to be shared, so it names no person, computer, project or place on
//! disk (ADR-16852): [`share_names`] collects the names and [`ShareNames`] takes them, and every
//! absolute path, out of the values that come from the system and out of the log lines.

use std::fmt::Write as _;
use std::path::PathBuf;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::privacy::ShareNames;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// Log lines a bug report carries by default.
pub const DEFAULT_LOG_LINES: usize = 200;
/// The most log lines a bug report carries (the ring keeps [`regia_core::log::ring::CAPACITY`]).
pub const MAX_LOG_LINES: usize = 500;
/// The notification source of the Help menu's system-information and bug-report lines.
pub const NOTIFY_SOURCE: &str = "help";

/// The window's display scale, recorded by the shell's UI pass when it changes so an agent call
/// (which has no egui context) can answer it.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct DisplayScale {
    /// The display's native pixels per point (the OS scale factor).
    pub native_pixels_per_point: f32,
    /// The pixels per point the editor draws at (native x the UI-scale zoom).
    pub pixels_per_point: f32,
}

/// Records the context's display scale in [`DisplayScale`] when it differs from the last one.
pub fn note_display_scale(ctx: &egui::Context, world: &mut World) {
    let scale = DisplayScale {
        native_pixels_per_point: ctx.native_pixels_per_point().unwrap_or(1.0),
        pixels_per_point: ctx.pixels_per_point(),
    };
    if world.get_resource::<DisplayScale>() != Some(&scale) {
        world.insert_resource(scale);
    }
}

/// Where Report a bug… writes, when set (tests and agents that want the file in a given folder);
/// otherwise `<user data>/bug-reports`.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct BugReportDir(pub PathBuf);

/// The names text made to be shared must not hold: this machine's home folder, account and
/// computer names, and the open project's folder and name.
#[must_use]
pub fn share_names(world: &World) -> ShareNames {
    let mut names = ShareNames::of_machine();
    if let Some(root) = crate::mesh_source::project_root(world) {
        names = names.with_project_root(&root);
        if let Some(name) = crate::window_session::manifest_project_name(&root) {
            names = names.with_project_name(&name);
        }
    }
    names
}

/// The GPU adapter the editor renders with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    /// The adapter name.
    pub name: String,
    /// The graphics backend (`vulkan`, `dx12`, `metal`, `gl`).
    pub backend: String,
    /// The driver name.
    pub driver: String,
    /// The driver version text.
    pub driver_info: String,
}

/// What Copy system information copies.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemInfo {
    /// The editor version.
    pub editor_version: String,
    /// The git revision baked at build time (`unknown` when none was).
    pub git_revision: String,
    /// The build profile (`dev`, `release`, `shipping`).
    pub profile: String,
    /// The GPU adapter; `None` without a render device (headless, `--no-gpu`).
    pub gpu: Option<GpuInfo>,
    /// `linux`, `windows`, `macos`.
    pub os: String,
    /// The OS version text (empty when unknown).
    pub os_version: String,
    /// The CPU architecture (`x86_64`, `aarch64`).
    pub arch: String,
    /// The display's native pixels per point; `None` before the first UI pass.
    pub native_pixels_per_point: Option<f32>,
    /// The UI-scale preference (`appearance.ui_scale`).
    pub ui_scale: f64,
}

impl SystemInfo {
    /// Gathers the fields from the world (render device, display scale, preferences) and the OS.
    /// The texts that come from outside the editor (drivers, the OS, the build environment) go
    /// through `names`, so every use of the fields is clean.
    #[must_use]
    pub fn gather(world: &World, names: &ShareNames) -> Self {
        let _span = tracing::info_span!("system_info_gather").entered();
        let gpu = world.get_resource::<regia_render::RenderDevice>().map(|device| {
            let info = device.adapter.get_info();
            GpuInfo {
                name: names.hide(&info.name),
                backend: format!("{:?}", info.backend).to_ascii_lowercase(),
                driver: names.hide(&info.driver),
                driver_info: names.hide(&info.driver_info),
            }
        });
        // The platform layer's record when the app installed one; probing reads OS files.
        let os_version = world.get_resource::<regia_platform::OsInfo>().map_or_else(
            || regia_platform::OsInfo::detect().version,
            |os| os.version.clone(),
        );
        Self {
            editor_version: env!("CARGO_PKG_VERSION").to_owned(),
            git_revision: names.hide(option_env!("REGIA_GIT_HASH").unwrap_or("unknown")),
            profile: names.hide(
                option_env!("REGIA_BUILD_PROFILE").unwrap_or(if cfg!(debug_assertions) {
                    "dev"
                } else {
                    "release"
                }),
            ),
            gpu,
            os: std::env::consts::OS.to_owned(),
            os_version: names.hide(&os_version),
            arch: std::env::consts::ARCH.to_owned(),
            native_pixels_per_point: world
                .get_resource::<DisplayScale>()
                .map(|scale| scale.native_pixels_per_point),
            ui_scale: world
                .get_resource::<crate::editor_prefs::EditorPreferences>()
                .map_or(1.0, |prefs| prefs.float("appearance.ui_scale")),
        }
    }

    /// The plain-text block the clipboard and the bug report carry: one `key: value` line each.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "Editor: Regia Engine {} ({})",
            self.editor_version, self.profile
        );
        let _ = writeln!(out, "Git revision: {}", self.git_revision);
        match &self.gpu {
            Some(gpu) => {
                let _ = writeln!(out, "GPU: {} ({})", gpu.name, gpu.backend);
                let _ = writeln!(out, "Driver: {} {}", gpu.driver, gpu.driver_info);
            }
            None => {
                let _ = writeln!(out, "GPU: none (no render device)");
            }
        }
        // ADR-14772: a build with the `upstream-wgpu-hal` opt-out lacks the vendored fixes.
        let _ = writeln!(
            out,
            "Graphics crates: wgpu-hal {}, naga {}",
            regia_render::pipeline_cache::WGPU_HAL_SOURCE,
            regia_render::pipeline_cache::NAGA_SOURCE
        );
        let version = if self.os_version.is_empty() {
            "unknown version"
        } else {
            self.os_version.as_str()
        };
        let _ = writeln!(out, "OS: {} {} ({})", self.os, version, self.arch);
        match self.native_pixels_per_point {
            Some(native) => {
                let _ = writeln!(out, "Display scale: {native} (UI scale {})", self.ui_scale);
            }
            None => {
                let _ = writeln!(out, "Display scale: unknown (UI scale {})", self.ui_scale);
            }
        }
        out
    }

    /// The `editor.system_info` answer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "editor_version": self.editor_version,
            "git_revision": self.git_revision,
            "profile": self.profile,
            "gpu": self.gpu.as_ref().map(|gpu| json!({
                "name": gpu.name,
                "backend": gpu.backend,
                "driver": gpu.driver,
                "driver_info": gpu.driver_info,
            })),
            "os": self.os,
            "os_version": self.os_version,
            "arch": self.arch,
            "display_scale": self.native_pixels_per_point,
            "ui_scale": self.ui_scale,
            // ADR-14772: `vendored` or `upstream` (the `upstream-wgpu-hal` opt-out).
            "wgpu_hal": regia_render::pipeline_cache::WGPU_HAL_SOURCE,
            "naga": regia_render::pipeline_cache::NAGA_SOURCE,
            "text": self.text(),
        })
    }
}

/// Help ▸ Copy system information: copies [`SystemInfo::text`] and posts a notification.
pub fn copy_system_info(ctx: &egui::Context, world: &mut World) {
    note_display_scale(ctx, world);
    let text = SystemInfo::gather(world, &share_names(world)).text();
    ctx.copy_text(text);
    world
        .get_resource_or_insert_with(crate::notifications::Notifications::default)
        .info(
            NOTIFY_SOURCE,
            &tr!(
                "ed-system-info-copied",
                "System information copied to the clipboard"
            ),
        );
}

/// The newest `lines` records of the log ring, oldest first, one `LEVEL target: message` line
/// each, without the paths and names [`ShareNames::hide_log_line`] takes out.
#[must_use]
pub fn recent_log(lines: usize, names: &ShareNames) -> Vec<String> {
    let query = regia_core::log::ring::LogQuery {
        limit: Some(lines.min(MAX_LOG_LINES)),
        ..Default::default()
    };
    let (records, _) = regia_core::log::ring::recent(&query);
    records
        .iter()
        .map(|record| {
            let message = names.hide_log_line(&record.message);
            format!("{} {}: {message}", record.level, record.target)
        })
        .collect()
}

/// The bug report's Markdown: the template, the system information and the log tail.
#[must_use]
pub fn bug_report_text(info: &SystemInfo, log: &[String]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# {}\n",
        tr!("ed-system-info-bug-report-title", "Bug report")
    );
    let _ = writeln!(
        out,
        "{}\n",
        tr!(
            "ed-system-info-bug-report-local",
            "Regia Engine wrote this file on this computer and sent nothing. Read it, remove anything private, then attach it where you report the bug."
        )
    );
    let _ = writeln!(
        out,
        "## {}\n",
        tr!("ed-system-info-bug-report-what", "What happened")
    );
    let _ = writeln!(
        out,
        "{}\n",
        tr!(
            "ed-system-info-bug-report-what-hint",
            "Describe what you did, what you expected, and what happened instead."
        )
    );
    let _ = writeln!(
        out,
        "## {}\n\n1. \n",
        tr!("ed-system-info-bug-report-steps", "Steps to reproduce")
    );
    let _ = writeln!(
        out,
        "## {}\n",
        tr!("ed-system-info-bug-report-system", "System information")
    );
    // Four backticks: a log line or adapter name holding three cannot close the block.
    let _ = writeln!(out, "````text\n{}````\n", info.text());
    let _ = writeln!(
        out,
        "## {}\n",
        tr!(
            "ed-system-info-bug-report-log",
            "Recent log ({ $count } lines, newest last)",
            count = log.len()
        )
    );
    out.push_str("````text\n");
    for line in log {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("````\n");
    out
}

/// The folder Report a bug… writes into.
#[must_use]
pub fn bug_report_dir(world: &World) -> PathBuf {
    world.get_resource::<BugReportDir>().map_or_else(
        || crate::crash_reports::user_data_base().join("bug-reports"),
        |dir| dir.0.clone(),
    )
}

/// A written bug report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BugReport {
    /// The file written.
    pub path: PathBuf,
    /// Its Markdown.
    pub text: String,
    /// The log lines it carries.
    pub log_lines: usize,
}

/// Writes a bug report with the newest `log_lines` log lines into [`bug_report_dir`] (a new
/// `bug-report-<n>.md` each time; it never overwrites one). Sends nothing.
///
/// # Errors
///
/// The folder or file cannot be written.
pub fn write_bug_report(world: &World, log_lines: usize) -> Result<BugReport, String> {
    let _span = tracing::info_span!("bug_report_write").entered();
    let names = share_names(world);
    let log = recent_log(log_lines, &names);
    let text = bug_report_text(&SystemInfo::gather(world, &names), &log);
    let dir = bug_report_dir(world);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // A stamp already taken this second gets a suffix: up to 1000 reports a second.
    let path = (0..1000u32)
        .map(|n| match n {
            0 => dir.join(format!("bug-report-{stamp}.md")),
            n => dir.join(format!("bug-report-{stamp}-{n}.md")),
        })
        .find(|path| !path.exists())
        .ok_or_else(|| format!("{}: too many bug reports this second", dir.display()))?;
    crate::atomic_write::write_atomic(&path, text.as_bytes())?;
    Ok(BugReport {
        path,
        text,
        log_lines: log.len(),
    })
}

/// Help ▸ Report a bug…: writes the report, opens it in the OS viewer, and posts a notification
/// naming the file (or the failure).
pub fn report_bug(ctx: &egui::Context, world: &mut World) {
    note_display_scale(ctx, world);
    let line = match write_bug_report(world, DEFAULT_LOG_LINES) {
        Ok(report) => {
            if let Err(error) = crate::package_job::open_path(&report.path) {
                tracing::warn!(target: "regia_editor", "bug report: {error}");
            }
            Ok(tr!(
                "ed-system-info-bug-report-written",
                "Bug report written to { $path } (nothing was sent)",
                path = report.path.display()
            ))
        }
        Err(error) => Err(tr!(
            "ed-system-info-bug-report-failed",
            "Bug report not written: { $error }",
            error = error
        )),
    };
    let mut notifications = world.get_resource_or_insert_with(crate::notifications::Notifications::default);
    match line {
        Ok(text) => notifications.info(NOTIFY_SOURCE, &text),
        Err(text) => notifications.error(NOTIFY_SOURCE, &text),
    };
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn bad(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

/// `editor.system_info`.
fn system_info(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(SystemInfo::gather(world, &share_names(world)).to_json())
}

/// `editor.bug_report { log_lines?, dry_run? }`.
fn bug_report(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let log_lines = match params.get("log_lines") {
        None | Some(Value::Null) => DEFAULT_LOG_LINES,
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n <= MAX_LOG_LINES)
            .ok_or_else(|| {
                bad(
                    "bad_log_lines",
                    format!("log_lines must be a whole number from 0 to {MAX_LOG_LINES}"),
                    "omit it for 200",
                )
            })?,
    };
    let dry_run = match params.get("dry_run") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err(bad("bad_dry_run", "dry_run must be a boolean", "true or false")),
    };
    if dry_run {
        let names = share_names(world);
        let log = recent_log(log_lines, &names);
        let text = bug_report_text(&SystemInfo::gather(world, &names), &log);
        return Ok(json!({
            "path": Value::Null,
            "text": text,
            "log_lines": log.len(),
            "written": false,
            "sent": false,
        }));
    }
    let report = write_bug_report(world, log_lines).map_err(|error| {
        RpcError::new(
            INVALID_PARAMS,
            "bug_report_write_failed",
            error,
            "check the folder's permissions and free space",
        )
    })?;
    Ok(json!({
        "path": report.path.display().to_string(),
        "text": report.text,
        "log_lines": report.log_lines,
        "written": true,
        "sent": false,
    }))
}

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.system_info",
                tool: "system_info",
                description: "Help ▸ Copy system information: the editor version, git revision, build profile, GPU \
                    adapter (name, backend, driver; null without a render device), OS and version, CPU architecture \
                    and display scale (the display's native pixels per point, null before the first UI pass; the \
                    UI-scale preference), `wgpu_hal` and `naga` (vendored: the engine's copies; upstream: the \
                    crates.io ones, a build with the upstream-wgpu-hal feature, ADR-14772), and `text`, the block \
                    the menu item copies. No path, account, computer or project name is in the answer: one that a \
                    driver or OS text holds is replaced by a mark such as [path] (ADR-16852).",
                params: &[],
                result: "{ editor_version, git_revision, profile, gpu: { name, backend, driver, driver_info } | null, \
                    os, os_version, arch, display_scale, ui_scale, wgpu_hal: vendored|upstream, \
                    naga: vendored|upstream, text }",
                mutating: false,
                permission: Permission::Read,
            },
            system_info as Handler,
        ),
        (
            MethodSchema {
                name: "editor.bug_report",
                tool: "bug_report",
                description: "Help ▸ Report a bug…: writes a local Markdown bug report (a template, the system \
                    information and the newest log lines) to a new file under the user data folder's bug-reports \
                    and answers its path and text; the menu item also opens it. Nothing is sent anywhere \
                    (`sent` is always false). The text holds no absolute path and no account, computer or project name; \
                    they are replaced by [path], [user], [host] and [project] (ADR-16852). `dry_run` answers the text without writing. bad_log_lines, \
                    bad_dry_run, bug_report_write_failed.",
                params: &[
                    ParamSchema {
                        name: "log_lines",
                        kind: "integer",
                        required: false,
                        description: "Newest log lines to include, 0 to 500 (default 200).",
                    },
                    ParamSchema {
                        name: "dry_run",
                        kind: "boolean",
                        required: false,
                        description: "Answer the text, write nothing (default false).",
                    },
                ],
                result: "{ path, text, log_lines, written, sent }",
                // Writes a file under the user data folder.
                mutating: true,
                permission: Permission::EditScene,
            },
            bug_report as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use regia_test_utils::no_path_canary::Canary;

    use super::*;

    fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
        let (_, handler) = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == name)
            .expect("registered method");
        handler(world, &params)
    }

    /// HLP-01: Copy system information copies the version, GPU, OS and display-scale block and
    /// posts a notification; Report a bug… writes a new local file with that block and the log
    /// tail, never overwriting one and sending nothing; the agent methods answer the same text and
    /// refuse bad parameters with documented codes.
    #[test]
    fn hlp01_system_info_copies_and_bug_report_stays_local() {
        let dir = regia_test_utils::unique_temp_dir("hlp01-bug-report");
        let mut world = World::new();
        world.insert_resource(BugReportDir(dir.clone()));

        // The menu item: the clipboard gets the block, the notification center a line.
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            copy_system_info(ui.ctx(), &mut world)
        });
        output.textures_delta.clear();
        let copied: Vec<&String> = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(copied.len(), 1, "{:?}", output.platform_output.commands);
        let copied = copied[0];
        for line in [
            "Editor: Regia Engine ",
            "Git revision: ",
            "GPU: none",
            "OS: ",
            "Display scale: ",
            "Graphics crates: wgpu-hal vendored, naga vendored",
        ] {
            assert!(copied.contains(line), "{line}: {copied}");
        }
        assert!(copied.contains(env!("CARGO_PKG_VERSION")), "{copied}");
        let notifications = world.resource::<crate::notifications::Notifications>();
        assert_eq!(notifications.len(), 1);
        assert!(
            world.get_resource::<DisplayScale>().is_some(),
            "the UI pass records the scale"
        );

        // The agent method answers the same block.
        let info = call(&mut world, "editor.system_info", json!({})).expect("system info");
        assert_eq!(info["text"].as_str(), Some(copied.as_str()), "{info}");
        assert!(
            info["gpu"].is_null() && info["display_scale"].is_number(),
            "{info}"
        );
        assert_eq!(info["editor_version"], env!("CARGO_PKG_VERSION"));
        // ADR-14772: the engine workspace's root patch table gives both vendored copies.
        assert_eq!(info["wgpu_hal"], "vendored", "{info}");
        assert_eq!(info["naga"], "vendored", "{info}");

        // The bug report: local file, the block and the newest log lines, nothing sent.
        regia_core::log::ring::push("WARN", "hlp01", "hlp01 marker line".to_owned());
        let dry = call(&mut world, "editor.bug_report", json!({ "dry_run": true })).expect("dry run");
        assert_eq!(
            (dry["written"].clone(), dry["sent"].clone()),
            (json!(false), json!(false))
        );
        assert!(
            std::fs::read_dir(&dir).into_iter().flatten().next().is_none(),
            "dry run writes nothing"
        );
        let first = call(&mut world, "editor.bug_report", json!({})).expect("report");
        let second = call(&mut world, "editor.bug_report", json!({ "log_lines": 1 })).expect("report");
        assert_eq!(first["sent"], false);
        let path = PathBuf::from(first["path"].as_str().expect("path"));
        assert!(path.starts_with(&dir), "{}", path.display());
        assert_ne!(first["path"], second["path"], "a report never overwrites another");
        let text = std::fs::read_to_string(&path).expect("written report");
        assert!(text.contains(copied.as_str()), "{text}");
        assert!(text.contains("WARN hlp01: hlp01 marker line"), "{text}");
        assert!(text.contains("sent nothing"), "{text}");
        assert_eq!(second["log_lines"], 1);

        for (params, code) in [
            (json!({ "log_lines": 501 }), "bad_log_lines"),
            (json!({ "log_lines": -1 }), "bad_log_lines"),
            (json!({ "dry_run": "yes" }), "bad_dry_run"),
        ] {
            let error = call(&mut world, "editor.bug_report", params).expect_err("refused");
            assert_eq!(error.data.expect("coded")["code"], code);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Text made to be shared names no person, machine or place on disk (ADR-16852): the copied
    /// block, `editor.system_info` and the bug report hold none of the home folder, account name,
    /// host name, project folder, project name or a planted folder, although the values the block
    /// is built from and the log do.
    #[test]
    fn shared_text_names_no_path_user_host_or_project() {
        const CHILD: &str = "REGIA_SYSTEM_INFO_CANARY_CHILD";
        const NAME: &str = "system_info::tests::shared_text_names_no_path_user_host_or_project";
        if std::env::var_os(CHILD).is_none() {
            // Names of this machine can be ordinary words (`root`), so the check runs in a process
            // that has canary names of its own.
            let home = regia_test_utils::TempDir::new("canary-home");
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("USER", "canaryuser")
                .env("USERNAME", "canaryuser")
                .env("LOGNAME", "canaryuser")
                .env("HOSTNAME", "canaryhost.example.lan")
                .env("COMPUTERNAME", "canaryhost")
                .output()
                .expect("test binary starts");
            let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
            assert!(text.contains("1 passed"), "{text}");
            assert!(output.status.success(), "{text}");
            return;
        }

        let planted = Canary::plant();
        let root = planted.path().join("Canary Harbor");
        std::fs::create_dir_all(&root).expect("project folder");
        std::fs::write(
            root.join(regia_core::brand::MANIFEST_FILE),
            "[project]\nname = \"Canary Tide\"\n",
        )
        .expect("manifest");
        let canary = Canary::from_env()
            .with_planted(&planted)
            .with_project(&root)
            .with_value("the project folder's name", "Canary Harbor")
            .with_value("the project's name", "Canary Tide");

        let home = std::env::var("HOME").expect("set by the parent");
        let project = root.display();
        let mut world = World::new();
        world.insert_resource(BugReportDir(planted.path().join("reports")));
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(regia_platform::OsInfo {
            version: format!("9.1 canaryuser@canaryhost {home}/os {project}/os.txt Canary Tide"),
            ..regia_platform::OsInfo::detect()
        });
        for line in [
            format!("loading {project}/assets/level one.scene.ron: not found"),
            format!("saved \"{home}/Documents/x.txt\" for canaryuser on canaryhost"),
            format!(
                "opened Canary Tide in Canary Harbor from {}",
                planted.path().display()
            ),
            r"C:\Users\someone\x.log and file:///home/someone/y".to_owned(),
        ] {
            regia_core::log::ring::push("WARN", "canary_check", line);
        }

        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            copy_system_info(ui.ctx(), &mut world)
        });
        output.textures_delta.clear();
        let copied = output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .expect("copied text");
        canary.assert_clean("the copied system information", &copied);

        let info = call(&mut world, "editor.system_info", json!({})).expect("system info");
        canary.assert_clean("editor.system_info", info.to_string());
        assert_eq!(info["text"].as_str(), Some(copied.as_str()), "one block for both");
        assert!(copied.contains("9.1 "), "the version itself stays: {copied}");

        let dry = call(&mut world, "editor.bug_report", json!({ "dry_run": true })).expect("dry run");
        canary.assert_clean("editor.bug_report dry_run", dry.to_string());
        let written = call(&mut world, "editor.bug_report", json!({})).expect("report");
        let path = PathBuf::from(written["path"].as_str().expect("path"));
        let text = std::fs::read_to_string(&path).expect("written report");
        canary.assert_clean("the bug report file", &text);
        assert!(text.contains(copied.as_str()), "the same block: {text}");
        assert!(
            text.contains("canary_check: loading "),
            "the log line stays: {text}"
        );
        assert!(text.contains("not found"), "{text}");
    }
}
