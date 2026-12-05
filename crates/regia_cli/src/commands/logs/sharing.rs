// SPDX-License-Identifier: MPL-2.0
//! `regia logs ask | on | off | status | send`: opt-in log sharing with the Regia team
//! (`docs/specs/28-log-contract.md` § 10, ADR-10631). The default is no; nothing is sent unless
//! the user said yes, except one report `regia logs send` shows and the user confirms.

use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

use clap::Args;
use regia_crash::relay::consent::{self, Answer};
use regia_crash::relay::outbox::HttpRelay;
use regia_crash::relay::scrub::Scrubber;
use regia_crash::relay::send::{LogSharing, Prepared, SendResult, SharingError, Status};
use regia_crash::relay::{self, Reason};
use serde_json::{Value, json};

/// `--json` only.
#[derive(Debug, Args)]
pub struct JsonArgs {
    /// Print one JSON object instead of text.
    #[arg(long)]
    pub json: bool,
}

/// Settings of `regia logs on`.
#[derive(Debug, Args)]
pub struct OnArgs {
    /// Your GitHub login, if you want the Regia team to be able to reach you about a report.
    #[arg(long)]
    pub tester: Option<String>,
    /// Print one JSON object instead of text.
    #[arg(long)]
    pub json: bool,
}

/// Settings of `regia logs send`.
#[derive(Debug, Args)]
pub struct SendArgs {
    /// One line on what went wrong (at most 300 characters; scrubbed like the logs).
    #[arg(long)]
    pub summary: Option<String>,
    /// Send without asking (you have seen what `--dry-run` lists).
    #[arg(long)]
    pub yes: bool,
    /// List what would be sent and send nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Leave the `regia doctor --redact` text out of the report.
    #[arg(long)]
    pub no_doctor: bool,
    /// Print one JSON object instead of text.
    #[arg(long)]
    pub json: bool,
}

struct Failure {
    code: &'static str,
    message: String,
}

impl From<SharingError> for Failure {
    fn from(error: SharingError) -> Self {
        Self {
            code: error.code(),
            message: regia_core::privacy::scrub_report(&error.to_string()),
        }
    }
}

fn finish(json: bool, result: Result<(Value, String), Failure>) -> ExitCode {
    match result {
        Ok((value, text)) => {
            if json {
                let mut value = value;
                value["ok"] = json!(true);
                println!("{value}");
            } else {
                print!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(failure) => {
            if json {
                println!(
                    "{}",
                    json!({"ok": false, "error": {"code": failure.code, "message": failure.message}})
                );
            } else {
                eprintln!("{}: {}", failure.code, failure.message);
            }
            ExitCode::FAILURE
        }
    }
}

/// The status as JSON (`regia logs status --json`, `logs.sharing_status`).
#[must_use]
pub fn status_json(status: &Status) -> Value {
    json!({
        "setting": status.setting(),
        "answer": status.consent.answer.as_str(),
        "enabled": status.consent.enabled(),
        "supported": status.supported,
        "install": status.consent.install_short(),
        "tester": status.consent.tester,
        "config_path": regia_core::privacy::scrub_home(&status.consent_path.display().to_string()),
        "outbox": status.outbox.iter().map(|q| json!({
            "id": q.id, "reason": q.reason.as_str(), "bytes": q.bytes,
            "attempts": q.attempts, "next_due_unix": q.next_due_unix,
        })).collect::<Vec<_>>(),
        "relay": relay::RELAY_URL,
    })
}

fn status_text(status: &Status) -> String {
    let mut text = format!("Log sharing: {}\n", status.line());
    text.push_str(&format!(
        "Setting saved in: {}\n",
        regia_core::privacy::scrub_home(&status.consent_path.display().to_string())
    ));
    if !status.outbox.is_empty() {
        text.push_str(&format!("{} report(s) wait to be sent.\n", status.outbox.len()));
    }
    text.push_str("What is sent, and what never is: book/user-guide/log-sharing.md\n");
    text
}

fn sharing() -> Result<LogSharing, Failure> {
    Ok(LogSharing::detect()?)
}

/// `regia logs status`.
pub fn run_status(args: &JsonArgs) -> ExitCode {
    let result = sharing().map(|sharing| {
        let status = sharing.status();
        (status_json(&status), status_text(&status))
    });
    finish(args.json, result)
}

/// `regia logs on`.
pub fn run_on(args: &OnArgs) -> ExitCode {
    finish(args.json, turn_on(args))
}

fn turn_on(args: &OnArgs) -> Result<(Value, String), Failure> {
    if let Some(tester) = args.tester.as_deref()
        && !consent::is_tester_login(tester.trim())
    {
        return Err(Failure {
            code: "logs_bad_tester",
            message: "--tester takes a GitHub login: letters, digits and hyphens, at most 40".into(),
        });
    }
    let sharing = sharing()?;
    sharing.turn_on(args.tester.as_deref())?;
    let status = sharing.status();
    let text = "Log sharing is on. Crash and error logs (scrubbed of paths, names, addresses and secrets) \
                go to the Regia team.\nTurn it off any time with `regia logs off`.\n"
        .to_owned();
    Ok((status_json(&status), text))
}

/// `regia logs off`.
pub fn run_off(args: &JsonArgs) -> ExitCode {
    let result = sharing().and_then(|sharing| {
        sharing.turn_off()?;
        let status = sharing.status();
        Ok((
            status_json(&status),
            "Log sharing is off. Nothing is sent; the install id and any waiting reports were deleted.\n"
                .to_owned(),
        ))
    });
    finish(args.json, result)
}

/// Reads one answer line from stdin: `true` only for `y` or `yes` (any case).
fn read_yes() -> bool {
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Whether stdin and stderr (where the question goes) are both a terminal: a person can answer.
fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Asks the question and saves the answer. `Ok(None)` without a terminal.
fn ask_and_save(sharing: &LogSharing) -> Result<Option<Answer>, SharingError> {
    if !interactive() {
        return Ok(None);
    }
    eprint!(
        "{}\nIf you say yes, Regia sends its own crash reports and logs (never your project, assets, \
         saves or screenshots), with home folders, user and host names, IP addresses and secrets \
         removed. Details: book/user-guide/log-sharing.md\n[y/N] ",
        consent::QUESTION
    );
    let _ = std::io::stderr().flush();
    if read_yes() {
        sharing.turn_on(None)?;
        Ok(Some(Answer::Yes))
    } else {
        sharing.turn_off()?;
        Ok(Some(Answer::No))
    }
}

/// `regia logs ask`.
pub fn run_ask(args: &JsonArgs) -> ExitCode {
    let result = sharing().and_then(|sharing| match ask_and_save(&sharing)? {
        None => Err(Failure {
            code: "logs_needs_terminal",
            message: "`regia logs ask` needs a terminal; ask the user, then run `regia logs on` or `regia logs off`".into(),
        }),
        Some(answer) => {
            let status = sharing.status();
            let text = match answer {
                Answer::Yes => "Saved: log sharing is on (`regia logs off` to stop).\n",
                _ => "Saved: log sharing is off. Nothing is sent.\n",
            };
            Ok((status_json(&status), text.to_owned()))
        }
    });
    finish(args.json, result)
}

/// The first-run note `regia new` gives (spec 28 § 10.1), on stderr so stdout stays the project
/// path: asks on a terminal when never answered, says nothing when answered, and prints one line
/// without a terminal. Never fails the command.
pub fn first_run_prompt() {
    let Ok(sharing) = LogSharing::detect() else {
        return;
    };
    if sharing.consent().answer != Answer::NotAnswered {
        return;
    }
    match ask_and_save(&sharing) {
        Ok(Some(Answer::Yes)) => eprintln!("Log sharing is on (`regia logs off` to stop)."),
        Ok(Some(_)) => eprintln!("Log sharing stays off. `regia logs on` turns it on later."),
        Ok(None) => eprintln!(
            "Log sharing with the Regia team is off (the default). To share crash logs, ask the user \
             \"{}\" and run `regia logs on` if they say yes.",
            consent::QUESTION
        ),
        Err(error) => tracing::warn!(target: "regia_cli", %error, "could not save the log-sharing answer"),
    }
}

/// Literal secrets of the current project the scrubber must hide: the agent endpoint token and
/// the MCP HTTP token, when `.regia/agent/` is in the working directory.
fn project_secrets(scrubber: &mut Scrubber) {
    for name in ["token", "mcp_http_token"] {
        if let Ok(text) = std::fs::read_to_string(std::path::Path::new(".regia/agent").join(name)) {
            scrubber.add_secret(&text);
        }
    }
}

fn prepare(sharing: &LogSharing, args: &SendArgs) -> Result<Prepared, Failure> {
    let mut scrubber = Scrubber::detect();
    project_secrets(&mut scrubber);
    let extras = if args.no_doctor {
        Vec::new()
    } else {
        vec![(
            "doctor.txt".to_owned(),
            crate::commands::doctor::redacted_report_text(),
        )]
    };
    Ok(sharing.prepare(Reason::Manual, args.summary.as_deref(), &extras, &scrubber)?)
}

/// What the report holds, for the user and `--json`.
#[must_use]
pub fn preview_json(prepared: &Prepared) -> Value {
    json!({
        "zip_bytes": prepared.bundle.zip.len(),
        "files": prepared.bundle.files.iter().map(|f| json!({
            "name": f.name, "bytes": f.bytes, "trimmed": f.trimmed,
        })).collect::<Vec<_>>(),
        "skipped_entries": prepared.bundle.skipped,
        "trimmed_bytes": prepared.bundle.trimmed_bytes,
        "manifest": serde_json::from_str::<Value>(&prepared.manifest.to_json()).unwrap_or(Value::Null),
        "relay": relay::relay_url_display(),
    })
}

fn preview_text(prepared: &Prepared) -> String {
    let mut text = String::from("This report would be sent to the Regia team:\n");
    for file in &prepared.bundle.files {
        text.push_str(&format!(
            "  {:>9} bytes  {}{}\n",
            file.bytes,
            file.name,
            if file.trimmed {
                " (oldest lines left out)"
            } else {
                ""
            }
        ));
    }
    text.push_str(&format!("  manifest: {}\n", prepared.manifest.to_json()));
    text.push_str(&format!(
        "  zip: {} bytes to {}\nPaths, user and host names, IP addresses, emails and secrets are already replaced.\n",
        prepared.bundle.zip.len(),
        relay::relay_url_display()
    ));
    text
}

/// `regia logs send`.
pub fn run_send(args: &SendArgs) -> ExitCode {
    finish(args.json, send(args))
}

fn send(args: &SendArgs) -> Result<(Value, String), Failure> {
    let sharing = sharing()?;
    let prepared = prepare(&sharing, args)?;
    let preview = preview_json(&prepared);
    if args.dry_run {
        let mut value = json!({"sent": false, "dry_run": true});
        value["report"] = preview;
        return Ok((value, preview_text(&prepared)));
    }
    if !args.yes {
        if !interactive() {
            return Err(Failure {
                code: "logs_send_needs_confirm",
                message: "show the user `regia logs send --dry-run`, then run `regia logs send --yes` if they agree".into(),
            });
        }
        eprint!("{}Send this report? [y/N] ", preview_text(&prepared));
        let _ = std::io::stderr().flush();
        if !read_yes() {
            return Ok((json!({"sent": false, "declined": true}), "Not sent.\n".to_owned()));
        }
    }
    let poster = HttpRelay::from_env();
    let result = sharing.send(&prepared, &poster)?;
    let flushed = sharing.flush(&poster);
    let (state, text) = match &result {
        SendResult::Sent => ("sent", "Sent. Thank you.\n".to_owned()),
        SendResult::Dropped { status } => (
            "dropped",
            format!("The relay refused the report (HTTP {status}); it was not kept.\n"),
        ),
        SendResult::Queued { why, .. } => (
            "queued",
            format!(
                "Not sent now ({}); it waits in the outbox and is retried later.\n",
                regia_core::privacy::scrub_report(why)
            ),
        ),
    };
    let mut value = json!({
        "sent": matches!(result, SendResult::Sent),
        "result": state,
        "outbox_sent": flushed.sent.len(),
        "outbox_left": sharing.status().outbox.len(),
    });
    if let SendResult::Dropped { status } = result {
        value["status"] = json!(status);
    }
    value["report"] = preview;
    Ok((value, text))
}
