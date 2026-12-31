// SPDX-License-Identifier: MPL-2.0
//! `regia setup uninstall` (spec 125 § 10): plans and removes only the items that `regia setup`
//! itself installed or wrote (as recorded in `setup-state.json`, plus editor preferences and
//! user caches). Projects are never removed (`kept: your projects`) and `rustup` itself is never
//! removed (`rustup self uninstall` is printed as information when setup installed it).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use clap::Args;
use serde_json::{Value, json};

use super::answers::{Answers, home};
use super::connect;
use super::host::{CommandSpec, Host};
use super::state::{InstalledItem, SetupState, write_atomic};
use super::steps::{Consent, Ctx, Toolchain, cargo_program, find_sdkmanager, rustup_program};
use super::{EXIT_FAILED, EXIT_NEEDS_USER, EXIT_OK, EXIT_USAGE, SETUP_SCHEMA, SetupError};

/// Arguments of `regia setup uninstall`.
#[derive(Debug, Clone, Args)]
pub struct UninstallArgs {
    /// Print the uninstall plan without removing anything (the default when `--items` is absent).
    #[arg(long)]
    pub plan: bool,
    /// Item ids to remove, comma separated (from `regia setup uninstall --plan --json`).
    #[arg(long, value_delimiter = ',')]
    pub items: Vec<String>,
    /// The user already agreed to removing the named items.
    #[arg(long)]
    pub yes: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Protected item ids that `regia setup uninstall` never removes.
const PROTECTED_IDS: &[&str] = &["projects_dir", "rustup", "project"];

#[derive(Debug, Clone)]
enum RemovalAction {
    RemoveDir { path: PathBuf, kind: String },
    RemoveFile { path: PathBuf },
    RemoveProfileLine { path: PathBuf, line: String },
    RemoveWindowsUserPath { entries: String },
    RemoveMcpEntry { mcp_path: PathBuf },
    UninstallToolchain { channel: String },
    RemoveRustTarget { target: String },
    UninstallCargoTool { krate: String },
    UninstallAndroidPackage { sdk: Option<PathBuf>, package: String },
}

#[derive(Debug, Clone)]
struct RemovableItem {
    id: String,
    kind: String,
    consent: Consent,
    summary: String,
    path: Option<PathBuf>,
    size_bytes: u64,
    order: u8,
    action: RemovalAction,
}

/// User cache folder `<user cache>/regia` resolved strictly from `host`'s environment (sandbox-safe).
fn user_cache_dir(host: &dyn Host) -> Option<PathBuf> {
    match host.os() {
        "windows" => host
            .env("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| home(host).map(|h| h.join("AppData").join("Local")))
            .map(|d| d.join("Regia").join("cache")),
        "macos" => home(host).map(|h| h.join("Library").join("Caches").join("regia")),
        _ => host
            .env("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|d| d.is_absolute())
            .or_else(|| home(host).map(|h| h.join(".cache")))
            .map(|d| d.join("regia")),
    }
}

fn path_size(path: &Path) -> u64 {
    if path.is_file() {
        return std::fs::metadata(path).map_or(0, |m| m.len());
    }
    if !path.is_dir() {
        return 0;
    }
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

fn unique_id(used: &mut BTreeSet<String>, base: &str) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    for n in 2usize.. {
        let cand = format!("{base}:{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    base.to_string()
}

fn build_plan_items(host: &dyn Host, state: &SetupState) -> Vec<RemovableItem> {
    let mut items = Vec::new();
    let mut used = BTreeSet::new();

    for entry in &state.installed {
        match entry.kind.as_str() {
            "engine_dir" | "android_sdk" | "jdk" | "gradle" | "zig" => {
                let Some(path) = &entry.path else { continue };
                if !path.exists() {
                    continue;
                }
                let id = unique_id(&mut used, &entry.kind);
                let order = if entry.kind == "android_sdk" { 40 } else { 30 };
                items.push(RemovableItem {
                    id,
                    kind: entry.kind.clone(),
                    consent: Consent::None,
                    summary: format!("Remove {} ({})", entry.kind, path.display()),
                    path: Some(path.clone()),
                    size_bytes: path_size(path),
                    order,
                    action: RemovalAction::RemoveDir {
                        path: path.clone(),
                        kind: entry.kind.clone(),
                    },
                });
            }
            "profile_line" => {
                let (Some(path), Some(line)) = (&entry.path, &entry.value) else {
                    continue;
                };
                let present =
                    std::fs::read_to_string(path).is_ok_and(|t| t.lines().any(|l| l.trim() == line.trim()));
                if !present {
                    continue;
                }
                let id = unique_id(&mut used, "profile_line");
                items.push(RemovableItem {
                    id,
                    kind: "profile_line".into(),
                    consent: Consent::WriteOutside,
                    summary: format!("Remove setup PATH line from {}", path.display()),
                    path: Some(path.clone()),
                    size_bytes: 0,
                    order: 20,
                    action: RemovalAction::RemoveProfileLine {
                        path: path.clone(),
                        line: line.clone(),
                    },
                });
            }
            "windows_user_path" => {
                let Some(entries) = &entry.value else { continue };
                let id = unique_id(&mut used, "windows_user_path");
                items.push(RemovableItem {
                    id,
                    kind: "windows_user_path".into(),
                    consent: Consent::WriteOutside,
                    summary: format!("Remove setup entries from Windows user Path ({entries})"),
                    path: None,
                    size_bytes: 0,
                    order: 20,
                    action: RemovalAction::RemoveWindowsUserPath {
                        entries: entries.clone(),
                    },
                });
            }
            "mcp_entry" => {
                let Some(path) = &entry.path else { continue };
                if !path.is_file() {
                    continue;
                }
                let id = unique_id(&mut used, "mcp_entry");
                items.push(RemovableItem {
                    id,
                    kind: "mcp_entry".into(),
                    consent: Consent::WriteOutside,
                    summary: format!("Remove `regia` MCP entry from {}", path.display()),
                    path: Some(path.clone()),
                    size_bytes: 0,
                    order: 15,
                    action: RemovalAction::RemoveMcpEntry {
                        mcp_path: path.clone(),
                    },
                });
            }
            "rust_target" => {
                let Some(target) = &entry.value else { continue };
                let id = unique_id(&mut used, &format!("rust_target:{target}"));
                items.push(RemovableItem {
                    id,
                    kind: "rust_target".into(),
                    consent: Consent::None,
                    summary: format!("Remove Rust target {target}"),
                    path: None,
                    size_bytes: 0,
                    order: 10,
                    action: RemovalAction::RemoveRustTarget {
                        target: target.clone(),
                    },
                });
            }
            "toolchain" => {
                let Some(channel) = &entry.value else { continue };
                let id = unique_id(&mut used, &format!("toolchain:{channel}"));
                items.push(RemovableItem {
                    id,
                    kind: "toolchain".into(),
                    consent: Consent::None,
                    summary: format!("Uninstall Rust toolchain {channel}"),
                    path: None,
                    size_bytes: 0,
                    order: 25,
                    action: RemovalAction::UninstallToolchain {
                        channel: channel.clone(),
                    },
                });
            }
            "cargo_tool" => {
                let Some(krate) = &entry.value else { continue };
                let id = unique_id(&mut used, &format!("cargo_tool:{krate}"));
                items.push(RemovableItem {
                    id,
                    kind: "cargo_tool".into(),
                    consent: Consent::None,
                    summary: format!("Uninstall cargo tool {krate}"),
                    path: None,
                    size_bytes: 0,
                    order: 22,
                    action: RemovalAction::UninstallCargoTool { krate: krate.clone() },
                });
            }
            "android_package" => {
                let Some(pkg) = &entry.value else { continue };
                let id = unique_id(&mut used, &format!("android_package:{pkg}"));
                items.push(RemovableItem {
                    id,
                    kind: "android_package".into(),
                    consent: Consent::None,
                    summary: format!("Uninstall Android package {pkg}"),
                    path: entry.path.clone(),
                    size_bytes: 0,
                    order: 12,
                    action: RemovalAction::UninstallAndroidPackage {
                        sdk: entry.path.clone(),
                        package: pkg.clone(),
                    },
                });
            }
            // `rustup`, `project`, `agent_profile` are never listed as standalone removable items:
            // projects are kept, rustup is info-only, and agent_profile resets with `mcp_entry`.
            _ => {}
        }
    }

    let prefs = host.config_dir().ok().map(|dir| dir.join("editor_prefs.ron"));
    if let Some(prefs) = prefs.filter(|p| p.is_file()) {
        let id = unique_id(&mut used, "editor_prefs");
        items.push(RemovableItem {
            id,
            kind: "editor_prefs".into(),
            consent: Consent::None,
            summary: format!("Remove editor preferences ({})", prefs.display()),
            size_bytes: path_size(&prefs),
            path: Some(prefs.clone()),
            order: 35,
            action: RemovalAction::RemoveFile { path: prefs },
        });
    }

    if let Some(cache) = user_cache_dir(host).filter(|d| d.is_dir()) {
        let id = unique_id(&mut used, "cache");
        items.push(RemovableItem {
            id,
            kind: "cache".into(),
            consent: Consent::None,
            summary: format!("Remove Regia caches ({})", cache.display()),
            size_bytes: path_size(&cache),
            path: Some(cache.clone()),
            order: 36,
            action: RemovalAction::RemoveDir {
                path: cache,
                kind: "cache".into(),
            },
        });
    }

    items
}

fn plan_json(answers: &Answers, state: &SetupState, items: &[RemovableItem]) -> Value {
    let rows: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut row = json!({
                "id": item.id,
                "kind": item.kind,
                "consent": item.consent.name(),
                "summary": item.summary,
                "size_bytes": item.size_bytes,
            });
            if let (Some(obj), Some(path)) = (row.as_object_mut(), &item.path) {
                obj.insert("path".into(), json!(path));
            }
            row
        })
        .collect();
    let reclaim: u64 = items.iter().map(|i| i.size_bytes).sum();
    let kept = vec![json!({
        "id": "projects_dir",
        "path": answers.projects_dir,
        "reason": "kept: your projects",
    })];
    let mut info = Vec::new();
    if state.installed.iter().any(|i| i.kind == "rustup") {
        info.push(json!({
            "id": "rustup",
            "command": "rustup self uninstall",
            "message": "rustup was installed by setup; Regia never removes rustup itself",
        }));
    }
    json!({
        "schema": SETUP_SCHEMA,
        "kind": "regia_setup_uninstall_plan",
        "items": rows,
        "kept": kept,
        "info": info,
        "totals": {
            "removable_items": items.len(),
            "reclaim_bytes": reclaim,
        },
    })
}

fn plan_text(answers: &Answers, state: &SetupState, items: &[RemovableItem]) -> String {
    let mut out = String::from("Regia Engine uninstall plan\n");
    if items.is_empty() {
        out.push_str("  (nothing removable recorded)\n");
    } else {
        for item in items {
            out.push_str(&format!(
                "  [{}] ({}) {} ({} bytes)\n",
                item.id,
                item.consent.name(),
                item.summary,
                item.size_bytes
            ));
        }
    }
    out.push_str(&format!(
        "kept: your projects ({})\n",
        answers.projects_dir.display()
    ));
    if state.installed.iter().any(|i| i.kind == "rustup") {
        out.push_str(
            "info: rustup was installed by setup; remove it yourself with `rustup self uninstall`\n",
        );
    }
    out
}

/// A path uninstall must not `remove_dir_all`.
///
/// Filesystem roots and their direct children (`/`, `/usr`, `C:\`, `C:\Windows`) are refused, as
/// are any path that contains `..` and any relative path: a relative path names another folder
/// whenever the command runs from another working folder.
/// `projects_dir` and the home directory are refused as well.
pub(super) fn is_unsafe_delete_target(host: &dyn Host, answers: &Answers, path: &Path) -> bool {
    if !path.is_absolute() || path == answers.projects_dir {
        return true;
    }
    if home(host).as_deref() == Some(path) {
        return true;
    }
    let mut depth = 0u32;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_)
            | std::path::Component::CurDir
            | std::path::Component::RootDir => {}
            std::path::Component::ParentDir => return true,
            std::path::Component::Normal(_) => depth += 1,
        }
    }
    depth < 2
}

fn ask_uninstall(items: &[&RemovableItem]) -> bool {
    eprint!("Remove {} setup item(s)? [y/N] ", items.len());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "Y" | "yes")
}

fn remove_windows_path_entries(existing: &str, remove_list: &str) -> String {
    let to_remove: Vec<String> = remove_list
        .split(';')
        .map(|s| s.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    existing
        .split(';')
        .filter(|entry| {
            // An empty entry is the user's own: `to_remove` holds none, so it is kept.
            let norm = entry.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase();
            !to_remove.iter().any(|r| r == &norm)
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn execute_removal(
    item: &RemovableItem,
    host: &dyn Host,
    answers: &Answers,
    state: &mut SetupState,
) -> Result<String, SetupError> {
    match &item.action {
        RemovalAction::RemoveDir { path, kind } => {
            if is_unsafe_delete_target(host, answers, path) {
                return Err(SetupError::new(
                    "uninstall_item_protected",
                    format!("refused to remove protected path {}", path.display()),
                    "projects, home, filesystem roots and their direct children are never removed by regia setup uninstall",
                ));
            }
            if path.exists() {
                std::fs::remove_dir_all(path).map_err(|err| {
                    SetupError::new(
                        "setup_step_failed",
                        format!("cannot remove {}: {err}", path.display()),
                        "close any process using that folder and retry",
                    )
                })?;
            }
            state
                .installed
                .retain(|i| !(i.kind == *kind && i.path.as_deref() == Some(path.as_path())));
            Ok(format!("removed {}", path.display()))
        }
        RemovalAction::RemoveFile { path } => {
            if path.is_file() {
                std::fs::remove_file(path).map_err(|err| {
                    SetupError::new(
                        "setup_step_failed",
                        format!("cannot remove {}: {err}", path.display()),
                        "check file permissions and retry",
                    )
                })?;
            }
            Ok(format!("removed {}", path.display()))
        }
        RemovalAction::RemoveProfileLine { path, line } => {
            if let Ok(text) = std::fs::read_to_string(path) {
                let target = line.trim();
                let kept_lines: Vec<&str> = text.lines().filter(|l| l.trim() != target).collect();
                let is_fish_dropin = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "regia.fish");
                if is_fish_dropin && kept_lines.iter().all(|l| l.trim().is_empty()) {
                    let _ = std::fs::remove_file(path);
                } else {
                    let mut updated = kept_lines.join("\n");
                    if !updated.is_empty() {
                        updated.push('\n');
                    }
                    write_atomic(path, updated.as_bytes()).map_err(|err| {
                        SetupError::new(
                            "setup_step_failed",
                            format!("cannot update {}: {err}", path.display()),
                            "check the shell profile's permissions and retry",
                        )
                    })?;
                }
            }
            state.installed.retain(|i| {
                !(i.kind == "profile_line"
                    && i.path.as_deref() == Some(path.as_path())
                    && i.value.as_deref() == Some(line.as_str()))
            });
            Ok(format!("removed setup PATH line from {}", path.display()))
        }
        RemovalAction::RemoveWindowsUserPath { entries } => {
            // A failed Get is not an empty Path: writing from "" would clear the user's Path.
            let Some(existing) = super::steps::windows_user_path(host) else {
                return Err(SetupError::new(
                    "setup_step_failed",
                    "cannot read the Windows user Path",
                    "check that PowerShell can read [Environment]::GetEnvironmentVariable('Path', 'User') and retry",
                ));
            };
            let updated = remove_windows_path_entries(&existing, entries);
            let args: Vec<String> = vec![
                "-NoProfile".into(),
                "-Command".into(),
                "[Environment]::SetEnvironmentVariable('Path', $env:REGIA_SETUP_NEW_PATH, 'User')".into(),
            ];
            let out = host.spawn(
                &CommandSpec::action("powershell", &args).with_env("REGIA_SETUP_NEW_PATH", &updated),
            )?;
            if !out.success {
                return Err(SetupError::new(
                    "setup_step_failed",
                    "failed to update Windows user Path via PowerShell",
                    "remove the Regia bin directory from your user Path in Environment Variables",
                ));
            }
            state
                .installed
                .retain(|i| !(i.kind == "windows_user_path" && i.value.as_deref() == Some(entries.as_str())));
            Ok("removed setup entries from Windows user Path".into())
        }
        RemovalAction::RemoveMcpEntry { mcp_path } => {
            if mcp_path.is_file() {
                let existing = std::fs::read_to_string(mcp_path).map_err(|err| {
                    SetupError::new(
                        "setup_step_failed",
                        format!("cannot read {}: {err}", mcp_path.display()),
                        "check file permissions",
                    )
                })?;
                if let Some(updated) = connect::remove_mcp_json(&existing, mcp_path)? {
                    write_atomic(mcp_path, updated.as_bytes()).map_err(|err| {
                        SetupError::new(
                            "setup_step_failed",
                            format!("cannot write {}: {err}", mcp_path.display()),
                            "check file permissions",
                        )
                    })?;
                }
            }
            if let Some(project) = mcp_path.parent() {
                let agent_path = regia_core::brand::project_state_dir(project).join("agent.toml");
                if agent_path.is_file()
                    && state
                        .installed
                        .iter()
                        .any(|i| i.kind == "agent_profile" && i.path.as_deref() == Some(agent_path.as_path()))
                {
                    let default_toml = connect::render_agent_toml("local").unwrap_or_default();
                    let _ = write_atomic(&agent_path, default_toml.as_bytes());
                    state.installed.retain(|i| {
                        !(i.kind == "agent_profile" && i.path.as_deref() == Some(agent_path.as_path()))
                    });
                }
            }
            state
                .installed
                .retain(|i| !(i.kind == "mcp_entry" && i.path.as_deref() == Some(mcp_path.as_path())));
            Ok(format!("removed regia MCP entry from {}", mcp_path.display()))
        }
        RemovalAction::RemoveRustTarget { target } => {
            let ctx = Ctx {
                host,
                answers,
                state,
                toolchain: Toolchain::for_engine(&answers.engine_dir),
            };
            if let Some(rustup) = rustup_program(&ctx) {
                let args: Vec<String> = vec![
                    "target".into(),
                    "remove".into(),
                    "--toolchain".into(),
                    ctx.toolchain.channel.clone(),
                    target.clone(),
                ];
                let out = host.spawn(&CommandSpec::action(&rustup, &args))?;
                if !out.success {
                    return Err(SetupError::new(
                        "setup_step_failed",
                        format!("rustup target remove {target} failed"),
                        "run `rustup target list --installed` to inspect installed targets",
                    ));
                }
            }
            state
                .installed
                .retain(|i| !(i.kind == "rust_target" && i.value.as_deref() == Some(target.as_str())));
            Ok(format!("removed Rust target {target}"))
        }
        RemovalAction::UninstallToolchain { channel } => {
            let ctx = Ctx {
                host,
                answers,
                state,
                toolchain: Toolchain::for_engine(&answers.engine_dir),
            };
            if let Some(rustup) = rustup_program(&ctx) {
                let args: Vec<String> = vec!["toolchain".into(), "uninstall".into(), channel.clone()];
                let out = host.spawn(&CommandSpec::action(&rustup, &args))?;
                if !out.success {
                    return Err(SetupError::new(
                        "setup_step_failed",
                        format!("rustup toolchain uninstall {channel} failed"),
                        "run `rustup toolchain list` to inspect installed toolchains",
                    ));
                }
            }
            state
                .installed
                .retain(|i| !(i.kind == "toolchain" && i.value.as_deref() == Some(channel.as_str())));
            Ok(format!("uninstalled Rust toolchain {channel}"))
        }
        RemovalAction::UninstallCargoTool { krate } => {
            let ctx = Ctx {
                host,
                answers,
                state,
                toolchain: Toolchain::for_engine(&answers.engine_dir),
            };
            let cargo = cargo_program(&ctx);
            let args: Vec<String> = vec!["uninstall".into(), krate.clone()];
            let out = host.spawn(&CommandSpec::action(&cargo, &args))?;
            if !out.success {
                return Err(SetupError::new(
                    "setup_step_failed",
                    format!("cargo uninstall {krate} failed"),
                    "check whether the crate is still installed with `cargo install --list`",
                ));
            }
            state
                .installed
                .retain(|i| !(i.kind == "cargo_tool" && i.value.as_deref() == Some(krate.as_str())));
            Ok(format!("uninstalled cargo tool {krate}"))
        }
        RemovalAction::UninstallAndroidPackage { sdk, package } => {
            // The SDK directory is already gone, so there is nothing for sdkmanager to remove.
            if sdk.as_ref().is_some_and(|path| !path.exists()) {
                state.installed.retain(|i: &InstalledItem| {
                    !(i.kind == "android_package" && i.value.as_deref() == Some(package.as_str()))
                });
                return Ok(format!("uninstalled Android package {package}"));
            }
            let ctx = Ctx {
                host,
                answers,
                state,
                toolchain: Toolchain::for_engine(&answers.engine_dir),
            };
            let Some(sdkmanager) = find_sdkmanager(&ctx) else {
                return Err(SetupError::new(
                    "setup_step_failed",
                    format!("sdkmanager is not installed; cannot uninstall `{package}`"),
                    "install the Android SDK command-line tools, or remove the package yourself, then retry",
                ));
            };
            let mut args = Vec::new();
            if let Some(dir) = sdk {
                args.push(format!("--sdk_root={}", dir.display()));
            }
            args.push("--uninstall".into());
            args.push(package.clone());
            let out = host.spawn(&CommandSpec::action(&sdkmanager, &args))?;
            if !out.success {
                return Err(SetupError::new(
                    "setup_step_failed",
                    format!("sdkmanager --uninstall {package} failed"),
                    "check your Android SDK folder and retry",
                ));
            }
            state.installed.retain(|i: &InstalledItem| {
                !(i.kind == "android_package" && i.value.as_deref() == Some(package.as_str()))
            });
            Ok(format!("uninstalled Android package {package}"))
        }
    }
}

/// Runs `regia setup uninstall` (`SetupCommand::Uninstall`).
pub fn run_command(
    u: &UninstallArgs,
    host: &dyn Host,
    answers: &Answers,
    state: &mut SetupState,
    config: &Path,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    if u.plan && !u.items.is_empty() {
        let err = SetupError::new(
            "setup_usage",
            "--plan prints the uninstall plan and cannot be combined with --items",
            "run `regia setup uninstall --plan` on its own, or pass `--items ... --yes` to remove",
        );
        super::report_error(out, u.json, &err);
        return EXIT_USAGE;
    }

    let items = build_plan_items(host, state);
    if u.plan || u.items.is_empty() {
        if u.json {
            super::write_line(out, &plan_json(answers, state, &items).to_string());
        } else {
            let _ = write!(out, "{}", plan_text(answers, state, &items));
        }
        return EXIT_OK;
    }

    // Validate every requested id before modifying anything.
    let mut selected: Vec<&RemovableItem> = Vec::new();
    for id in &u.items {
        if PROTECTED_IDS.contains(&id.as_str()) {
            let err = SetupError::new(
                "uninstall_item_protected",
                format!("`{id}` is protected and never removed by regia setup uninstall"),
                "projects stay on disk and rustup is removed only by `rustup self uninstall`",
            );
            super::report_error(out, u.json, &err);
            return EXIT_USAGE;
        }
        let Some(found) = items.iter().find(|i| i.id == *id) else {
            let err = SetupError::new(
                "uninstall_item_unknown",
                format!("`{id}` is not a removable item in the uninstall plan"),
                "run `regia setup uninstall --plan --json` for the removable item ids",
            );
            super::report_error(out, u.json, &err);
            return EXIT_USAGE;
        };
        if !selected.iter().any(|s| s.id == found.id) {
            selected.push(found);
        }
    }

    if !u.yes && (!terminal || !ask_uninstall(&selected)) {
        let err = SetupError::new(
            "setup_needs_user",
            "removing setup items needs the user's consent",
            "ask the user, then pass `--items ... --yes`",
        );
        super::report_error(out, u.json, &err);
        return EXIT_NEEDS_USER;
    }

    // Remove dependent items before their parents (e.g., rust_target before toolchain,
    // android_package before android_sdk).
    selected.sort_by_key(|i| i.order);

    let mut removed = Vec::new();
    for item in selected {
        if u.json {
            super::write_line(
                out,
                &json!({"item": item.id, "event": "start", "summary": item.summary}).to_string(),
            );
        }
        match execute_removal(item, host, answers, state) {
            Ok(detail) => {
                if let Err(err) = state.save(config) {
                    super::report_error(out, u.json, &err);
                    return EXIT_FAILED;
                }
                removed.push(item.id.clone());
                if u.json {
                    super::write_line(
                        out,
                        &json!({"item": item.id, "event": "removed", "result": detail}).to_string(),
                    );
                } else {
                    super::write_line(out, &format!("[removed] {}: {detail}", item.id));
                }
            }
            Err(err) => {
                let _ = state.save(config);
                if u.json {
                    super::write_line(
                        out,
                        &json!({"item": item.id, "event": "failed", "code": err.code, "message": err.message, "fix": err.fix}).to_string(),
                    );
                    super::write_line(
                        out,
                        &json!({"event": "end", "exit": EXIT_FAILED, "removed": removed}).to_string(),
                    );
                } else {
                    super::report_error(out, false, &err);
                }
                return EXIT_FAILED;
            }
        }
    }

    if u.json {
        super::write_line(
            out,
            &json!({"event": "end", "exit": EXIT_OK, "removed": removed}).to_string(),
        );
    }
    EXIT_OK
}
