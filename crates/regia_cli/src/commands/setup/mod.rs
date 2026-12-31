// SPDX-License-Identifier: MPL-2.0
//! `regia setup`: plan, run and record the steps that install Regia Engine on this machine
//! (spec 125 §§ 6.3 to 6.5, ADR-10187; book `agents/setup.md`).
//!
//! - `regia setup [--plan] [--json]` prints the plan: every step with its state, consent class,
//!   admin flag, sizes and, for the user's own steps, the exact command. It changes nothing.
//! - `regia setup run [--steps a,b] [--yes] [--json]` runs the named steps in plan order (without
//!   `--steps`: only the `todo` steps whose consent class is `none`). It never runs an `admin` or
//!   `user_only` step: naming one prints its command and exits 3 (`needs_user`).
//! - `regia setup status [--json]` prints the state file; `regia setup answers set|get` saves and
//!   reads the plan's answers.
//!
//! Every child process goes through [`host::Host::spawn`], which refuses elevation tools
//! (`setup_admin_refused`). The state file is written atomically after every step, so an
//! interrupted run resumes at the step that did not finish.

pub mod answers;
pub mod archive;
pub mod client_config;
pub mod connect;
pub mod download;
pub mod host;
pub mod state;
pub mod steps;
#[cfg(test)]
mod tests;
pub mod uninstall;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use answers::Answers;
use host::Host;
use state::SetupState;
use steps::{Consent, Ctx, STEPS, StepState, StepView, Toolchain};

/// Version of the plan, status and event documents.
pub const SETUP_SCHEMA: u32 = 1;

/// Exit code: done, or the plan printed.
pub const EXIT_OK: u8 = 0;
/// Exit code: a step failed.
pub const EXIT_FAILED: u8 = 1;
/// Exit code: a usage error (unknown step, bad answer).
pub const EXIT_USAGE: u8 = 2;
/// Exit code: stopped at a step that needs the user (licence or administrator command).
pub const EXIT_NEEDS_USER: u8 = 3;

/// Every error code `regia setup` reports (`book/agents/setup.md` documents each).
pub const ERROR_CODES: &[&str] = &[
    "setup_usage",
    "setup_state_newer",
    "setup_state_unreadable",
    "setup_state_write_failed",
    "setup_step_unknown",
    "setup_step_blocked",
    "setup_step_failed",
    "setup_step_manual",
    "setup_needs_user",
    "setup_answer_invalid",
    "setup_spawn_failed",
    "setup_admin_refused",
    "download_failed",
    "download_hash_mismatch",
    "download_no_space",
    "disk_short",
    "archive_no_tools_for_host",
    "engine_dir_not_empty",
    "engine_version_mismatch",
    "path_profile_unknown",
    "connect_client_unknown",
    "connect_config_unparsable",
    "licence_not_accepted",
    "licence_changed",
    "licence_needs_user",
    "licence_not_found",
    "licence_parse_failed",
    "licence_unreadable",
    "licence_placeholder_unapproved",
    "licence_write_failed",
    "system_packages_distro_unknown",
    "rustup_missing",
    "gpu_software_only",
    "gpu_none",
    "verify_sample_failed",
    "verify_screenshot_uniform",
    "setup_interrupted",
    "connect_home_unset",
    "connect_scope_invalid",
    "connect_flag_mismatch",
    "seat_off",
    "seat_invalid",
    "seat_io",
    "uninstall_item_unknown",
    "uninstall_item_protected",
    "config_dir_unresolved",
    "config_dir_remote",
];

/// The `pkg-config` arguments of the `system_packages` check (the fake host's tests answer it).
#[cfg(test)]
fn steps_pkg_config_line() -> String {
    steps::PKG_CONFIG_LIBS.join(" ")
}

/// A `regia setup` failure: a stable lowercase code, a message and a fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupError {
    /// Stable code (`book/agents/setup.md`).
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
    /// What fixes it.
    pub fix: String,
}

impl SetupError {
    /// A new error.
    pub fn new(code: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        debug_assert!(
            ERROR_CODES.contains(&code),
            "undocumented setup error code {code}"
        );
        Self {
            code,
            message: message.into(),
            fix: fix.into(),
        }
    }
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}); fix: {}", self.message, self.code, self.fix)
    }
}

impl std::error::Error for SetupError {}

impl From<regia_core::user_config::UserConfigError> for SetupError {
    fn from(error: regia_core::user_config::UserConfigError) -> Self {
        Self::new(
            error.code(),
            error.to_string(),
            format!(
                "set {} to a folder on a drive of this computer and run the command again",
                regia_core::user_config::CONFIG_DIR_ENV
            ),
        )
    }
}

/// Arguments of `regia setup`.
#[derive(Debug, Clone, Args)]
pub struct SetupArgs {
    /// What to do; none prints the plan.
    #[command(subcommand)]
    pub command: Option<SetupCommand>,
    /// Print the plan (the default without a subcommand): every step, its consent class and
    /// sizes. Changes nothing.
    #[arg(long)]
    pub plan: bool,
    /// Print JSON (schema 1, `book/agents/setup.md`) instead of text.
    #[arg(long)]
    pub json: bool,
    /// Use `key=value` as an answer for this call only (repeatable; `answers set` saves one).
    #[arg(long = "answer", value_name = "KEY=VALUE")]
    pub answers: Vec<String>,
}

/// The subcommands of `regia setup`.
#[derive(Debug, Clone, Subcommand)]
pub enum SetupCommand {
    /// Run steps: the named ones (`--steps`), else only those that need no consent.
    Run(RunArgs),
    /// Print the state file: answers, each step's last result, what setup installed.
    Status(StatusArgs),
    /// Save or read the plan's answers.
    #[command(subcommand)]
    Answers(AnswersCommand),
    /// Connect or disconnect a game project's MCP client entry and agent permissions profile.
    Connect(connect::ConnectArgs),
    /// Plan or remove only the items that `regia setup` itself installed or wrote (spec 125 § 10).
    Uninstall(uninstall::UninstallArgs),
}

/// Arguments of `regia setup run`.
#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Step ids to run, comma separated, in any order (they run in plan order).
    #[arg(long, value_delimiter = ',')]
    pub steps: Vec<String>,
    /// The user already agreed to the named steps' downloads and writes (never covers `admin` or
    /// `user_only` steps).
    #[arg(long)]
    pub yes: bool,
    /// Print one JSON line per step event.
    #[arg(long)]
    pub json: bool,
    /// Use `key=value` as an answer for this run only (repeatable).
    #[arg(long = "answer", value_name = "KEY=VALUE")]
    pub answers: Vec<String>,
}

/// Arguments of `regia setup status`.
#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// `regia setup answers set|get`.
#[derive(Debug, Clone, Subcommand)]
pub enum AnswersCommand {
    /// Save answers (`key=value` ...) in the state file.
    Set {
        /// `key=value` pairs.
        #[arg(required = true, value_name = "KEY=VALUE")]
        pairs: Vec<String>,
    },
    /// Print the answers in force (saved ones and defaults).
    Get {
        /// One key only.
        key: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

/// The engine this `regia` runs from: `<engine>/bin/regia`, `<engine>/target/<profile>/regia`, or
/// the checkout [`regia_cli::new_project::engine_checkout`] finds (`REGIA_ENGINE_DIR`, the
/// executable's folders, a debug build's checkout; ADR-10544), when that is an engine folder.
pub fn running_engine(exe: &Path) -> Option<PathBuf> {
    let is_engine = regia_cli::new_project::is_engine_dir;
    let parent = exe.parent()?;
    if parent.file_name().is_some_and(|n| n == "bin") && parent.parent().is_some_and(is_engine) {
        return parent.parent().map(Path::to_path_buf);
    }
    let up2 = parent.parent()?;
    if up2.file_name().is_some_and(|n| n == "target") && up2.parent().is_some_and(is_engine) {
        return up2.parent().map(Path::to_path_buf);
    }
    regia_cli::new_project::engine_checkout()
}

/// Runs `regia setup` on this machine.
pub fn run(args: &SetupArgs) -> ExitCode {
    let host = host::System::with_interrupt_handlers();
    let engine = running_engine(&host.regia_exe());
    ExitCode::from(run_with(
        args,
        &host,
        engine,
        &mut regia_cli::console::stdout(),
        regia_cli::console::interactive(),
    ))
}

/// One plan row.
#[derive(Debug, Clone)]
pub struct PlannedStep {
    /// The catalogue entry.
    pub step: &'static steps::Step,
    /// Its view for these answers.
    pub view: StepView,
}

/// A computed plan.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The answers it was made for.
    pub answers: Answers,
    /// The steps that exist on this OS, in plan order.
    pub steps: Vec<PlannedStep>,
}

impl std::fmt::Debug for steps::Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Step").field("id", &self.id).finish()
    }
}

/// Plans every step for `answers`.
pub fn plan(host: &dyn Host, answers: &Answers, state: &SetupState) -> Plan {
    let ctx = Ctx {
        host,
        answers,
        state,
        toolchain: Toolchain::for_engine(&answers.engine_dir),
    };
    let mut rows: Vec<PlannedStep> = STEPS
        .iter()
        .filter(|s| (s.applies)(host.os()))
        .map(|s| PlannedStep {
            step: s,
            view: (s.check)(&ctx),
        })
        .collect();
    let licence_done = rows
        .iter()
        .any(|r| r.step.id == "licence" && r.view.state == StepState::Done);
    let mut states: Vec<StepState> = rows.iter().map(|r| r.view.state.clone()).collect();
    for (i, row) in rows.iter().enumerate() {
        if row.view.state != StepState::Todo {
            continue;
        }
        let id = row.step.id;
        if !licence_done && id != "licence" && !steps::BEFORE_LICENCE.contains(&id) {
            states[i] = StepState::Blocked("licence".into());
            continue;
        }
        let waits = steps::depends_on(id).iter().find(|dep| {
            rows.iter()
                .zip(&states)
                .any(|(r, st)| r.step.id == **dep && matches!(st, StepState::Todo | StepState::Blocked(_)))
        });
        if let Some(dep) = waits {
            states[i] = StepState::Blocked((*dep).to_string());
        }
    }
    for (row, state) in rows.iter_mut().zip(states) {
        row.view.state = state;
    }
    Plan {
        answers: answers.clone(),
        steps: rows,
    }
}

/// A volume that is short of space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskShort {
    /// The folder the steps write into.
    pub volume: PathBuf,
    /// Bytes the steps need there.
    pub needed: u64,
    /// Bytes free there.
    pub free: u64,
}

/// Per volume: the bytes the `todo`/`blocked` steps among `ids` (all when empty) need, against
/// the free space. Only shortfalls are returned.
pub fn disk_short(host: &dyn Host, plan: &Plan, ids: &[&str]) -> Vec<DiskShort> {
    let mut by_volume: Vec<(PathBuf, u64)> = Vec::new();
    for row in &plan.steps {
        if !ids.is_empty() && !ids.contains(&row.step.id) {
            continue;
        }
        if !matches!(row.view.state, StepState::Todo | StepState::Blocked(_)) {
            continue;
        }
        let (Some(volume), Some(bytes)) = (&row.view.volume, row.view.disk_bytes) else {
            continue;
        };
        match by_volume.iter_mut().find(|(v, _)| v == volume) {
            Some((_, total)) => *total += bytes,
            None => by_volume.push((volume.clone(), bytes)),
        }
    }
    by_volume
        .into_iter()
        .filter_map(|(volume, needed)| {
            let free = host.free_bytes(&volume)?;
            (needed > free).then_some(DiskShort { volume, needed, free })
        })
        .collect()
}

fn pending(view: &StepView) -> bool {
    matches!(view.state, StepState::Todo | StepState::Blocked(_))
}

/// The plan document (schema 1).
pub fn plan_json(host: &dyn Host, plan: &Plan) -> Value {
    let mut download: u64 = 0;
    let mut disk: u64 = 0;
    let mut admin_steps = 0;
    let mut needs_user: Vec<&str> = Vec::new();
    let rows: Vec<Value> = plan
        .steps
        .iter()
        .map(|r| {
            let v = &r.view;
            if pending(v) {
                download += v.download_bytes.unwrap_or(0);
                disk += v.disk_bytes.unwrap_or(0);
                if r.step.admin {
                    admin_steps += 1;
                }
                if !v.consent.runnable() && !v.optional {
                    needs_user.push(r.step.id);
                }
            }
            let mut row = json!({
                "id": r.step.id,
                "state": v.state.name(),
                "consent": v.consent.name(),
                "admin": r.step.admin,
                "summary": v.summary,
                "download_bytes": v.download_bytes,
                "disk_bytes": v.disk_bytes,
                "depends_on": steps::depends_on(r.step.id),
            });
            let obj = row.as_object_mut().expect("object literal");
            if let StepState::Blocked(by) = &v.state {
                obj.insert("blocked_by".into(), json!(by));
            }
            for (key, value) in [
                ("user_command", &v.user_command),
                ("why", &v.why),
                ("source", &v.source),
                ("fix", &v.fix),
            ] {
                if let Some(value) = value {
                    obj.insert(key.into(), json!(value));
                }
            }
            if let Some(code) = v.code {
                obj.insert("code".into(), json!(code));
            }
            if v.estimate {
                obj.insert("estimate".into(), json!(true));
            }
            if v.optional {
                obj.insert("optional".into(), json!(true));
            }
            if let Some(volume) = &v.volume {
                obj.insert("volume".into(), json!(volume));
            }
            row
        })
        .collect();
    let short: Vec<Value> = disk_short(host, plan, &[])
        .into_iter()
        .map(|s| {
            json!({"code": "disk_short", "volume": s.volume, "needed_bytes": s.needed, "free_bytes": s.free,
                   "missing_bytes": s.needed - s.free})
        })
        .collect();
    json!({
        "schema": SETUP_SCHEMA,
        "kind": "regia_setup_plan",
        "engine_version": regia_core::engine_version::CURRENT.to_string(),
        "host": format!("{}-{}", host.os(), host.arch()),
        "regia_path": host.regia_exe(),
        "answers": plan.answers.to_json(),
        "steps": rows,
        "totals": {
            "download_bytes": download,
            "disk_bytes": disk,
            "admin_steps": admin_steps,
            "needs_user": needs_user,
            "disk_short": short,
        },
    })
}

fn size_label(bytes: Option<u64>) -> String {
    match bytes {
        None => "size decided by your package manager".into(),
        Some(0) => "nothing".into(),
        Some(b) if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        Some(b) => format!("{} MB", b.div_ceil(1_000_000)),
    }
}

/// The plan as text.
pub fn plan_text(host: &dyn Host, plan: &Plan) -> String {
    let doc = plan_json(host, plan);
    let mut out = format!(
        "Regia Engine setup plan ({} on {}; engine folder {})\n",
        regia_core::engine_version::CURRENT,
        doc["host"].as_str().unwrap_or(""),
        plan.answers.engine_dir.display()
    );
    for r in &plan.steps {
        let v = &r.view;
        let state = match &v.state {
            StepState::Blocked(by) => format!("blocked by {by}"),
            s => s.name().to_string(),
        };
        out.push_str(&format!(
            "[{state}] {} ({}): {}\n",
            r.step.id,
            v.consent.name(),
            v.summary
        ));
        if pending(v) && v.consent != Consent::None {
            out.push_str(&format!(
                "    download {}, disk {}{}\n",
                size_label(v.download_bytes),
                size_label(v.disk_bytes),
                if v.estimate { " (estimate)" } else { "" }
            ));
        }
        if pending(v) {
            if let Some(cmd) = &v.user_command {
                out.push_str(&format!("    you run: {cmd}\n"));
            }
            if let Some(fix) = &v.fix {
                out.push_str(&format!("    fix: {fix}\n"));
            }
        }
    }
    let totals = &doc["totals"];
    out.push_str(&format!(
        "Total: download {}, disk {}\n",
        size_label(totals["download_bytes"].as_u64()),
        size_label(totals["disk_bytes"].as_u64())
    ));
    for s in totals["disk_short"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "disk_short: {} needs {} more\n",
            s["volume"].as_str().unwrap_or(""),
            size_label(s["missing_bytes"].as_u64())
        ));
    }
    out
}

fn write_line(out: &mut dyn std::io::Write, text: &str) {
    let _ = writeln!(out, "{text}");
}

fn report_error(out: &mut dyn std::io::Write, json_out: bool, err: &SetupError) {
    if json_out {
        write_line(
            out,
            &json!({"schema": SETUP_SCHEMA, "ok": false, "code": err.code, "message": err.message, "fix": err.fix}).to_string(),
        );
    } else {
        eprintln!("error: {err}");
    }
}

/// `regia setup` against `host`; returns the exit code. `terminal` is whether the user can be
/// asked (stdin and stderr are terminals).
pub fn run_with(
    args: &SetupArgs,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    let json_out = args.json
        || match &args.command {
            Some(SetupCommand::Run(r)) => r.json,
            Some(SetupCommand::Status(s)) => s.json,
            Some(SetupCommand::Answers(AnswersCommand::Get { json, .. })) => *json,
            Some(SetupCommand::Connect(c)) => c.json,
            Some(SetupCommand::Uninstall(u)) => u.json,
            _ => false,
        };
    if args.plan && args.command.is_some() {
        let err = SetupError::new(
            "setup_usage",
            "--plan prints the plan and takes no subcommand",
            "run `regia setup --plan` on its own",
        );
        report_error(out, json_out, &err);
        return EXIT_USAGE;
    }
    let loaded = host
        .config_dir()
        .and_then(|config| SetupState::load(&config).map(|state| (config, state)));
    let (config, mut state) = match loaded {
        Ok(loaded) => loaded,
        Err(err) => {
            report_error(out, json_out, &err);
            return EXIT_FAILED;
        }
    };
    match &args.command {
        None => {
            let answers = match answers::resolve(host, &state.answers, &args.answers, engine) {
                Ok(a) => a,
                Err(err) => {
                    report_error(out, args.json, &err);
                    return EXIT_USAGE;
                }
            };
            let plan = plan(host, &answers, &state);
            if args.json {
                write_line(out, &plan_json(host, &plan).to_string());
            } else {
                let _ = write!(out, "{}", plan_text(host, &plan));
            }
            EXIT_OK
        }
        Some(SetupCommand::Status(s)) => {
            let path = SetupState::path_in(&config);
            if s.json {
                let doc = json!({"schema": SETUP_SCHEMA, "kind": "regia_setup_status", "path": path,
                                 "exists": path.is_file(), "state": serde_json::to_value(&state).unwrap_or(Value::Null)});
                write_line(out, &doc.to_string());
            } else {
                write_line(
                    out,
                    &format!(
                        "state file: {}{}",
                        path.display(),
                        if path.is_file() { "" } else { " (not written yet)" }
                    ),
                );
                for (id, r) in &state.steps {
                    write_line(
                        out,
                        &format!(
                            "{id}: {} {}{}",
                            r.state,
                            r.result,
                            r.code.as_deref().map(|c| format!(" ({c})")).unwrap_or_default()
                        ),
                    );
                }
                for i in &state.installed {
                    write_line(
                        out,
                        &format!(
                            "installed by setup: {} {}{}",
                            i.kind,
                            i.value.as_deref().unwrap_or(""),
                            i.path
                                .as_ref()
                                .map(|p| format!(" {}", p.display()))
                                .unwrap_or_default()
                        ),
                    );
                }
            }
            EXIT_OK
        }
        Some(SetupCommand::Answers(AnswersCommand::Set { pairs })) => {
            for pair in pairs {
                match answers::parse_answer(host, pair) {
                    Ok((k, v)) => {
                        state.answers.insert(k, v);
                    }
                    Err(err) => {
                        report_error(out, args.json, &err);
                        return EXIT_USAGE;
                    }
                }
            }
            state.regia_path = Some(host.regia_exe());
            if let Err(err) = state.save(&config) {
                report_error(out, args.json, &err);
                return EXIT_FAILED;
            }
            EXIT_OK
        }
        Some(SetupCommand::Answers(AnswersCommand::Get { key, json: json_out })) => {
            let answers = match answers::resolve(host, &state.answers, &args.answers, engine) {
                Ok(a) => a,
                Err(err) => {
                    report_error(out, *json_out, &err);
                    return EXIT_USAGE;
                }
            };
            let all = answers.to_json();
            if let Some(key) = key {
                let Some(value) = all.get(key.as_str()) else {
                    report_error(
                        out,
                        *json_out,
                        &SetupError::new(
                            "setup_answer_invalid",
                            format!("`{key}` is not an answer key"),
                            answers::ANSWER_KEYS.join(", "),
                        ),
                    );
                    return EXIT_USAGE;
                };
                write_line(
                    out,
                    &if *json_out {
                        value.to_string()
                    } else {
                        value.as_str().map_or_else(|| value.to_string(), str::to_string)
                    },
                );
                return EXIT_OK;
            }
            if *json_out {
                let saved: Vec<&String> = state.answers.keys().collect();
                write_line(
                    out,
                    &json!({"schema": SETUP_SCHEMA, "answers": all, "saved": saved}).to_string(),
                );
            } else {
                for k in answers::ANSWER_KEYS {
                    let v = &all[*k];
                    let saved = if state.answers.contains_key(*k) {
                        ""
                    } else {
                        " (default)"
                    };
                    write_line(
                        out,
                        &format!(
                            "{k} = {}{saved}",
                            v.as_str().map_or_else(|| v.to_string(), str::to_string)
                        ),
                    );
                }
            }
            EXIT_OK
        }
        Some(SetupCommand::Run(r)) => {
            let mut overrides = args.answers.clone();
            overrides.extend(r.answers.iter().cloned());
            let answers = match answers::resolve(host, &state.answers, &overrides, engine) {
                Ok(a) => a,
                Err(err) => {
                    report_error(out, r.json, &err);
                    return EXIT_USAGE;
                }
            };
            run_steps(r, host, &answers, &mut state, &config, out, terminal)
        }
        Some(SetupCommand::Connect(c)) => {
            let answers = match answers::resolve(host, &state.answers, &args.answers, engine) {
                Ok(a) => a,
                Err(err) => {
                    report_error(out, c.json, &err);
                    return EXIT_USAGE;
                }
            };
            connect::run_command(c, host, &answers, &mut state, &config, out, terminal)
        }
        Some(SetupCommand::Uninstall(u)) => {
            let answers = match answers::resolve(host, &state.answers, &args.answers, engine) {
                Ok(a) => a,
                Err(err) => {
                    report_error(out, u.json, &err);
                    return EXIT_USAGE;
                }
            };
            uninstall::run_command(u, host, &answers, &mut state, &config, out, terminal)
        }
    }
}

/// One step event (`--json`: one line each).
fn event(out: &mut dyn std::io::Write, json_out: bool, step: &str, event: &str, extra: Value) {
    if json_out {
        let mut doc = json!({"step": step, "event": event});
        if let (Some(obj), Value::Object(more)) = (doc.as_object_mut(), extra) {
            obj.extend(more);
        }
        write_line(out, &doc.to_string());
    } else {
        let detail = extra
            .get("message")
            .or_else(|| extra.get("summary"))
            .or_else(|| extra.get("result"))
            .and_then(Value::as_str)
            .unwrap_or("");
        eprintln!(
            "[{event}] {step}{}{detail}",
            if detail.is_empty() { "" } else { ": " }
        );
        if let Some(cmd) = extra.get("user_command").and_then(Value::as_str) {
            eprintln!("    you run: {cmd}");
        }
        if let Some(fix) = extra.get("fix").and_then(Value::as_str) {
            eprintln!("    fix: {fix}");
        }
    }
}

fn end(out: &mut dyn std::io::Write, json_out: bool, code: u8, needs_user: &[&str]) -> u8 {
    if json_out {
        write_line(
            out,
            &json!({"event": "end", "exit": code, "needs_user": needs_user}).to_string(),
        );
    }
    code
}

fn ask(step: &str, view: &StepView) -> bool {
    eprint!(
        "Run step {step} ({}; download {}, disk {})? [y/N] ",
        view.summary,
        size_label(view.download_bytes),
        size_label(view.disk_bytes)
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "Y" | "yes")
}

fn run_steps(
    r: &RunArgs,
    host: &dyn Host,
    answers: &Answers,
    state: &mut SetupState,
    config: &Path,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    let json_out = r.json;
    for id in &r.steps {
        if steps::step(id).is_none_or(|s| !(s.applies)(host.os())) {
            let err = SetupError::new(
                "setup_step_unknown",
                format!("`{id}` is not a setup step on this machine"),
                "run regia setup --plan --json for the step ids",
            );
            report_error(out, json_out, &err);
            return EXIT_USAGE;
        }
    }
    let named: Vec<&str> = STEPS
        .iter()
        .map(|s| s.id)
        .filter(|id| r.steps.iter().any(|n| n == id))
        .collect();
    state.regia_path = Some(host.regia_exe());

    // Admin steps never run: naming one prints its command and stops before anything else runs
    // or is probed. The licence is checked (a file read) and reported the same way when not done.
    let mut needs_user: Vec<&str> = Vec::new();
    for id in &named {
        let Some(s) = steps::step(id) else { continue };
        if s.consent == Consent::Admin {
            let ctx = Ctx {
                host,
                answers,
                state,
                toolchain: Toolchain::for_engine(&answers.engine_dir),
            };
            let command = admin_command(&ctx, s.id);
            event(
                out,
                json_out,
                id,
                "needs_user",
                json!({"code": "setup_needs_user", "user_command": command,
                "message": "an administrator command: regia setup never runs it; the user runs it, then regia setup --plan checks again",
                "fix": "the user runs the user_command in their own terminal"}),
            );
            needs_user.push(id);
        } else if s.consent == Consent::UserOnly {
            let ctx = Ctx {
                host,
                answers,
                state,
                toolchain: Toolchain::for_engine(&answers.engine_dir),
            };
            let view = (s.check)(&ctx);
            if view.state == StepState::Done {
                event(out, json_out, id, "done", json!({"result": view.summary}));
            } else {
                event(
                    out,
                    json_out,
                    id,
                    "needs_user",
                    json!({"code": "licence_needs_user", "user_command": view.user_command,
                    "message": "only the user accepts the licence", "fix": "the user runs the user_command in their own terminal"}),
                );
                needs_user.push(id);
            }
        }
    }
    if !needs_user.is_empty() {
        let _ = state.save(config);
        return end(out, json_out, EXIT_NEEDS_USER, &needs_user);
    }

    let toolchain = Toolchain::for_engine(&answers.engine_dir);
    let first = plan(host, answers, state);
    let selected: Vec<&'static str> = if named.is_empty() {
        first
            .steps
            .iter()
            .filter(|p| p.view.state == StepState::Todo && p.view.consent == Consent::None)
            .map(|p| p.step.id)
            .collect()
    } else {
        named
            .iter()
            .filter(|id| steps::step(id).is_some_and(|s| s.consent.runnable()))
            .copied()
            .collect()
    };
    // Space first: nothing is downloaded when the selected steps would not fit.
    let short = disk_short(host, &first, &selected);
    if let Some(s) = short.first() {
        let err = SetupError::new(
            "download_no_space",
            format!(
                "{} has {} free; the selected steps need {}",
                s.volume.display(),
                size_label(Some(s.free)),
                size_label(Some(s.needed))
            ),
            "free space there, or choose another folder (regia setup answers set engine_dir=... / projects_dir=...)",
        );
        event(
            out,
            json_out,
            "",
            "failed",
            json!({"code": err.code, "message": err.message, "fix": err.fix}),
        );
        return end(out, json_out, EXIT_FAILED, &[]);
    }
    for id in selected {
        // Check again right before the step: the steps before it changed the machine.
        let current = plan(host, answers, state);
        let Some(row) = current.steps.iter().find(|p| p.step.id == id) else {
            continue;
        };
        let view = &row.view;
        match &view.state {
            StepState::Done => {
                event(
                    out,
                    json_out,
                    id,
                    "done",
                    json!({"result": view.summary, "already": true}),
                );
                continue;
            }
            StepState::Skipped => {
                event(out, json_out, id, "skipped", json!({"summary": view.summary}));
                continue;
            }
            StepState::Blocked(by) => {
                let err = SetupError::new(
                    "setup_step_blocked",
                    format!("{id} waits for {by}"),
                    view.fix.clone().unwrap_or_else(|| blocked_fix(state, by)),
                );
                event(
                    out,
                    json_out,
                    id,
                    "failed",
                    json!({"code": err.code, "message": err.message, "fix": err.fix, "blocked_by": by}),
                );
                return end(out, json_out, EXIT_FAILED, &[]);
            }
            StepState::Todo => {}
        }
        if matches!(view.consent, Consent::Download | Consent::WriteOutside)
            && !r.yes
            && (!terminal || !ask(id, view))
        {
            let err = SetupError::new(
                "setup_needs_user",
                format!("{id} needs the user's consent ({})", view.consent.name()),
                "ask the user, then pass the step in --steps with --yes",
            );
            event(
                out,
                json_out,
                id,
                "needs_user",
                json!({"code": err.code, "message": err.message, "fix": err.fix}),
            );
            let _ = state.save(config);
            return end(out, json_out, EXIT_NEEDS_USER, &[id]);
        }
        event(
            out,
            json_out,
            id,
            "start",
            json!({"summary": view.summary, "consent": view.consent.name()}),
        );
        let ctx = Ctx {
            host,
            answers,
            state,
            toolchain: toolchain.clone(),
        };
        let mut installed = Vec::new();
        let result = (row.step.action)(&ctx, &mut installed);
        for item in &installed {
            state.installed(item.kind, id, item.path.as_deref(), item.value.as_deref());
        }
        match result {
            Ok(line) => {
                state.record(id, "done", &line, None);
                if let Err(err) = state.save(config) {
                    report_error(out, json_out, &err);
                    return end(out, json_out, EXIT_FAILED, &[]);
                }
                event(out, json_out, id, "done", json!({"result": line}));
            }
            Err(err) => {
                let st = if err.code == "setup_needs_user" {
                    "needs_user"
                } else {
                    "failed"
                };
                state.record(id, st, &err.message, Some(err.code));
                let _ = state.save(config);
                event(
                    out,
                    json_out,
                    id,
                    if st == "failed" { "failed" } else { "needs_user" },
                    json!({"code": err.code, "message": err.message, "fix": err.fix}),
                );
                let (code, needs): (u8, Vec<&str>) = if st == "failed" {
                    (EXIT_FAILED, Vec::new())
                } else {
                    (EXIT_NEEDS_USER, vec![id])
                };
                return end(out, json_out, code, &needs);
            }
        }
    }
    let _ = state.save(config);
    end(out, json_out, EXIT_OK, &[])
}

/// The fix of a step blocked by `by`. A `by` the state file records as done, whose check no longer
/// finds its result (a cleaned target folder, a moved `CARGO_TARGET_DIR`), is named as such: the
/// user is not told to run "first" a step they already ran without being told why it counts as
/// not done.
fn blocked_fix(state: &SetupState, by: &str) -> String {
    if state.steps.get(by).is_some_and(|r| r.state == "done") {
        format!(
            "{by} ran before, but its result is gone (regia setup --plan shows what {by} looks for): run the {by} step again"
        )
    } else {
        format!("run the {by} step first (regia setup --plan shows why it is not done)")
    }
}

/// An admin step's command without probing the machine (`os-release` and the adapters only).
fn admin_command(ctx: &Ctx, id: &str) -> Option<String> {
    match id {
        "system_packages" | "diagnostic_tools" => {
            let release = ctx.host.os_release().unwrap_or_default();
            steps::distro_family(&release).map(|d| {
                if id == "system_packages" {
                    d.build_command()
                } else {
                    d.diagnostic_command()
                }
            })
        }
        "xcode_clt" => Some("xcode-select --install".into()),
        _ => {
            let step = steps::step(id)?;
            (step.check)(ctx).user_command
        }
    }
}
