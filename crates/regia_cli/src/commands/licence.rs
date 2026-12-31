// SPDX-License-Identifier: MPL-2.0
//! `regia licence`: read the release's licence, report its acceptance, and record a person's
//! acceptance (spec 125 § 8; ADR-10330).
//!
//! `show` prints the summary or the full text, `status` reports whether this release is accepted,
//! `accept` is interactive only (a person types `I accept` in their own terminal), and
//! `export-record` writes a record a CI machine can point `REGIA_LICENCE_RECORD` at.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::setup::host::{Host, System};
use super::setup::state::SetupState;
use super::setup::{EXIT_FAILED, EXIT_NEEDS_USER, EXIT_OK, SetupError, running_engine};

/// The licence descriptor file name at the engine root (spec 125 § 8).
pub const LICENCE_FILE: &str = "licence.ron";
/// The binding text file name.
pub const LICENCE_TEXT: &str = "LICENSE";
/// The placeholder summary an unapproved release ships; a release whose summary is still the
/// placeholder must not be accepted nor packaged (ADR-10330, ADR-10345).
pub const SUMMARY_PLACEHOLDER: &str = "(owner to write)";
/// `how`: typed by the user in a terminal.
pub const HOW_TERMINAL: &str = "terminal";
/// `how`: no acceptance was needed (an open-source licence).
pub const HOW_NOT_REQUIRED: &str = "not_required";
/// `how`: the editor's first-run dialog accepted it.
/// Editor surface; no dialog consumes it yet.
#[allow(dead_code)]
pub const HOW_EDITOR_DIALOG: &str = "editor_dialog";
/// `via`: the record was carried into this machine from a record file.
#[allow(dead_code)]
pub const VIA_RECORD_FILE: &str = "record_file";
/// The environment variable naming a record file a headless editor or test accepts.
pub const RECORD_ENV: &str = "REGIA_LICENCE_RECORD";

/// `licence.ron` (spec 125 § 8, schema 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LicenceFile {
    /// The licence version (matches `LICENSE`).
    pub version: String,
    /// A one-line title.
    pub title: String,
    /// SHA-256 of `LICENSE`, lowercase hex.
    pub sha256: String,
    /// Whether a binding acceptance is required.
    pub requires_acceptance: bool,
    /// The summary lines the owner wrote (it is legal text; only the owner approves it).
    pub summary: Vec<String>,
}

impl LicenceFile {
    /// Parses `licence.ron` text.
    ///
    /// # Errors
    ///
    /// `licence_parse_failed`.
    pub fn parse(text: &str) -> Result<Self, SetupError> {
        let value: Value = ron::from_str(text).map_err(parse_failed)?;
        serde_json::from_value(value).map_err(parse_failed)
    }
}

fn parse_failed(err: impl std::fmt::Display) -> SetupError {
    SetupError::new(
        "licence_parse_failed",
        format!("{LICENCE_FILE} is not a licence descriptor: {err}"),
        "ship a descriptor with `version`, `title`, `sha256`, `requires_acceptance` and `summary`",
    )
}

/// Whether a licence's `summary` is still unapproved: it has no non-blank line, or one of its lines
/// is the placeholder. Blank lines never approve a placeholder (`["(owner to write)", ""]` is
/// unapproved), and an empty summary is not owner-written text either. A release whose summary is
/// unapproved must not be accepted (`regia licence accept`), exported (`regia licence
/// export-record`) nor packaged (`regia package`) (ADR-10330, ADR-10345, ADR-10811).
pub fn is_placeholder_summary(summary: &[String]) -> bool {
    let lines: Vec<&str> = summary
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    lines.is_empty() || lines.contains(&SUMMARY_PLACEHOLDER)
}

/// `licence_placeholder_unapproved` unless `licence`'s summary is approved.
///
/// # Errors
///
/// `licence_placeholder_unapproved` when [`is_placeholder_summary`] holds.
fn refuse_placeholder(licence: &LicenceFile, what: &str) -> Result<(), SetupError> {
    if is_placeholder_summary(&licence.summary) {
        return Err(SetupError::new(
            "licence_placeholder_unapproved",
            format!(
                "this release's licence summary is still the placeholder `{SUMMARY_PLACEHOLDER}`; it is not approved"
            ),
            format!(
                "the owner replaces the placeholder summary in `licence.ron` with the release's real summary before it can be {what}"
            ),
        ));
    }
    Ok(())
}

/// `licence_unreadable` for a `licence.ron` at `path` that exists but cannot be read.
fn unreadable(path: &Path, err: &std::io::Error) -> SetupError {
    SetupError::new(
        "licence_unreadable",
        format!("cannot read {}: {err}", path.display()),
        "check the engine root's `licence.ron` is readable",
    )
}

/// The engine folders that may hold `LICENCE_FILE`: an explicit `engine` first, then the running
/// engine, then the state file's `engine_dir` answer.
fn engine_candidates(host: &dyn Host, engine: Option<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(engine) = engine {
        out.push(engine);
    }
    if let Some(engine) = running_engine(&host.regia_exe()) {
        out.push(engine);
    }
    if let Ok(state) = host.config_dir().and_then(|dir| SetupState::load(&dir))
        && let Some(dir) = state.answers.get("engine_dir").and_then(Value::as_str)
    {
        out.push(PathBuf::from(dir));
    }
    out
}

/// Reads `licence.ron` from the first candidate engine folder that has one. A `licence.ron` that is
/// present is that candidate's descriptor: blank or malformed text is a parse error and an
/// unreadable file is `licence_unreadable`, never a fall-through to a later candidate (ADR-10778,
/// ADR-10811). This matches the `regia package` gate.
///
/// # Errors
///
/// `licence_parse_failed` for a present `licence.ron` that does not parse (blank included),
/// `licence_unreadable` for one that cannot be read.
pub fn find_licence(host: &dyn Host, engine: Option<PathBuf>) -> Result<Option<LicenceFile>, SetupError> {
    for dir in engine_candidates(host, engine) {
        let path = dir.join(LICENCE_FILE);
        if std::fs::metadata(&path).is_err() {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(|err| unreadable(&path, &err))?;
        return LicenceFile::parse(&text).map(Some);
    }
    Ok(None)
}

/// The engine folder that holds `LICENSE`, `None` when no candidate is an engine root with it.
pub fn licence_text_dir(host: &dyn Host, engine: Option<PathBuf>) -> Option<PathBuf> {
    engine_candidates(host, engine)
        .into_iter()
        .find(|d| d.join(LICENCE_TEXT).is_file())
}

/// The recorded licence acceptance (spec 125 § 8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LicenceRecord {
    /// The licence version that was accepted.
    pub licence_version: String,
    /// The SHA-256 of `LICENSE` at acceptance time.
    pub sha256: String,
    /// When it was accepted, seconds since the Unix epoch.
    pub accepted_at: u64,
    /// `terminal`, `editor_dialog` or `not_required`.
    pub how: String,
    /// `record_file` when a record carried it into this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// The random id a terminal acceptance prints (not a security token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
}

impl LicenceRecord {
    /// The record as the state file's `licence` object.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Parses a record file's text.
    ///
    /// # Errors
    ///
    /// `licence_parse_failed`.
    /// Headless/CI entry point; currently called from the editor gate and tests.
    #[allow(dead_code)]
    pub fn parse(text: &str) -> Result<Self, SetupError> {
        serde_json::from_str(text).map_err(|err| {
            SetupError::new(
                "licence_parse_failed",
                format!("the licence record is not a record: {err}"),
                "regia licence export-record writes the record; point REGIA_LICENCE_RECORD at that file",
            )
        })
    }

    /// Whether this record accepts `licence` (a match on the licence `sha256`).
    pub fn accepts(&self, licence: &LicenceFile) -> bool {
        self.sha256 == licence.sha256
    }
}

/// The recorded acceptance already in the state file, if any.
fn recorded(host: &dyn Host) -> Option<LicenceRecord> {
    let state = SetupState::load(&host.config_dir().ok()?).ok()?;
    state.licence.and_then(|v| serde_json::from_value(v).ok())
}

/// Arguments of `regia licence`.
#[derive(Debug, Clone, Args)]
pub struct LicenceArgs {
    /// What to do; none prints the summary.
    #[command(subcommand)]
    pub command: Option<LicenceCommand>,
    /// Print the summary instead of the full text.
    #[arg(long)]
    pub summary: bool,
    /// Print JSON (schema 1) instead of text.
    #[arg(long)]
    pub json: bool,
}

/// The subcommands of `regia licence`.
#[derive(Debug, Clone, Subcommand)]
pub enum LicenceCommand {
    /// Print the licence text: the summary with `--summary`, the full text otherwise.
    Show(ShowArgs),
    /// Report whether this release's licence is accepted.
    #[command(name = "status")]
    Status(StatusArgs),
    /// Accept the licence interactively: type `I accept` exactly in your own terminal.
    Accept(AcceptArgs),
    /// Write a licence record a CI machine can point `REGIA_LICENCE_RECORD` at.
    ExportRecord(ExportArgs),
}

/// Arguments of `regia licence show`.
#[derive(Debug, Clone, Args)]
pub struct ShowArgs {
    /// Print the summary only.
    #[arg(long)]
    pub summary: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `regia licence status`.
#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `regia licence accept`.
#[derive(Debug, Clone, Args)]
pub struct AcceptArgs {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `regia licence export-record`.
#[derive(Debug, Clone, Args)]
pub struct ExportArgs {
    /// Write the record to this file instead of stdout.
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

/// Runs `regia licence` on this machine.
pub fn run(args: &LicenceArgs) -> ExitCode {
    let host = System::new();
    let engine = running_engine(&host.regia_exe());
    ExitCode::from(run_with(
        args,
        &host,
        engine,
        &mut regia_cli::console::stdout(),
        &mut std::io::stdin(),
        regia_cli::console::interactive(),
    ))
}

/// `regia licence` against `host`, returning the exit code. `terminal` is whether stdin and stderr
/// are real terminals (a person can be asked); when it is false `accept` refuses with
/// `licence_needs_user`.
pub fn run_with(
    args: &LicenceArgs,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
    stdin: &mut dyn std::io::Read,
    terminal: bool,
) -> u8 {
    let result = dispatch(args, host, engine, out, stdin, terminal);
    match result {
        Ok(code) => code,
        Err(err) => {
            report_error(out, wants_json(args), &err);
            exit_for(&err)
        }
    }
}

/// Whether the command asked for JSON: `regia licence --json` or the subcommand's own `--json`
/// (`regia licence status --json` sets only the subcommand's flag; ADR-10778).
fn wants_json(args: &LicenceArgs) -> bool {
    args.json
        || match &args.command {
            Some(LicenceCommand::Show(s)) => s.json,
            Some(LicenceCommand::Status(s)) => s.json,
            Some(LicenceCommand::Accept(a)) => a.json,
            Some(LicenceCommand::ExportRecord(_)) | None => false,
        }
}

/// Dispatches to a subcommand's handler.
fn dispatch(
    args: &LicenceArgs,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
    stdin: &mut dyn std::io::Read,
    terminal: bool,
) -> Result<u8, SetupError> {
    match &args.command {
        None => show(&args.summary, args.json, host, engine, out),
        Some(LicenceCommand::Show(s)) => show(&s.summary, s.json, host, engine, out),
        Some(LicenceCommand::Status(s)) => status(s.json, host, engine, out),
        Some(LicenceCommand::Accept(a)) => accept(a.json, host, engine, out, stdin, terminal),
        Some(LicenceCommand::ExportRecord(e)) => export_record(e.out.as_deref(), host, engine, out),
    }
}

/// The exit code for a [`SetupError`] (licence codes map to 1 or 3).
fn exit_for(err: &SetupError) -> u8 {
    match err.code {
        "licence_needs_user" => EXIT_NEEDS_USER,
        _ => EXIT_FAILED,
    }
}

/// Prints the error: one JSON line on stdout when `json`, else a line on stderr.
fn report_error(out: &mut dyn std::io::Write, json_out: bool, err: &SetupError) {
    if json_out {
        let _ = writeln!(
            out,
            "{}",
            json!({"ok": false, "code": err.code, "message": err.message, "fix": err.fix})
        );
    } else {
        eprintln!("error: {err}");
    }
}

/// `regia licence show`: prints the summary or the full `LICENSE` text.
///
/// # Errors
///
/// `licence_not_found` when no engine folder has a `licence.ron`, `licence_parse_failed` for one
/// that does not parse.
fn show(
    summary: &bool,
    json: bool,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
) -> Result<u8, SetupError> {
    let Some(licence) = find_licence(host, engine.clone())? else {
        return Err(SetupError::new(
            "licence_not_found",
            format!("no `{LICENCE_FILE}` in any engine folder"),
            format!("ship `{LICENCE_FILE}` (schema 1) beside `{LICENCE_TEXT}` at the engine root"),
        ));
    };
    if json {
        let _ = writeln!(
            out,
            "{}",
            json!({
                "version": licence.version,
                "title": licence.title,
                "sha256": licence.sha256,
                "requires_acceptance": licence.requires_acceptance,
                "summary": licence.summary,
            })
        );
        return Ok(EXIT_OK);
    }
    if *summary {
        print_summary(out, &licence);
        return Ok(EXIT_OK);
    }
    if let Some(dir) = licence_text_dir(host, engine) {
        let text = std::fs::read(dir.join(LICENCE_TEXT)).unwrap_or_default();
        let _ = out.write_all(&text);
    } else {
        print_summary(out, &licence);
    }
    Ok(EXIT_OK)
}

fn print_summary(out: &mut dyn std::io::Write, licence: &LicenceFile) {
    let _ = writeln!(out, "{} (v{})", licence.title, licence.version);
    for line in &licence.summary {
        let _ = writeln!(out, "{line}");
    }
}

/// `regia licence status`: whether this release's licence is accepted and, when the recorded hash
/// differs, `changed`.
///
/// # Errors
///
/// `licence_parse_failed` when the engine's `licence.ron` does not parse: a malformed descriptor is
/// surfaced, never masked as "no licence" (ADR-10345).
fn status(
    json: bool,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
) -> Result<u8, SetupError> {
    // An `Err` here is a `licence_parse_failed`: a broken descriptor must be reported, not hidden
    // behind `licence_version: "none"` and exit 0 (ADR-10345).
    let licence = find_licence(host, engine)?;
    let record = recorded(host);
    let (version, sha256, requires, accepted, changed) = match &licence {
        None => (String::from("none"), String::new(), false, false, false),
        Some(l) => (
            l.version.clone(),
            l.sha256.clone(),
            l.requires_acceptance,
            record.as_ref().is_some_and(|r| r.accepts(l)),
            record.as_ref().is_some_and(|r| r.sha256 != l.sha256),
        ),
    };
    if json {
        let record_json = record.map(|r| {
            let mut v = r.to_value();
            if let Some(obj) = v.as_object_mut() {
                obj.remove("accepted_at");
            }
            v
        });
        let _ = writeln!(
            out,
            "{}",
            json!({
                "licence_version": version,
                "sha256": sha256,
                "requires_acceptance": requires,
                "accepted": accepted,
                "changed": changed,
                "record": record_json,
            })
        );
    } else {
        let _ = writeln!(out, "licence: {version}");
        let _ = writeln!(out, "accepted: {accepted}");
        if changed {
            let _ = writeln!(out, "changed: the recorded licence differs from this release's");
        }
    }
    Ok(EXIT_OK)
}

/// `regia licence accept`: records a person's acceptance. A licence that needs acceptance is
/// interactive only: it refuses a piped stdin or a `REGIA_LICENCE_RECORD` pre-answer
/// (`licence_needs_user`), asks the user to type `I accept` exactly, and records a receipt.
///
/// # Errors
///
/// `licence_not_found`, `licence_needs_user` off a terminal or for any non-interactive pre-answer,
/// `licence_parse_failed`, or the state file cannot be written.
fn accept(
    json: bool,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
    stdin: &mut dyn std::io::Read,
    terminal: bool,
) -> Result<u8, SetupError> {
    let Some(licence) = find_licence(host, engine.clone())? else {
        return Err(SetupError::new(
            "licence_not_found",
            format!("no `{LICENCE_FILE}` in any engine folder"),
            format!("ship `{LICENCE_FILE}` (schema 1) beside `{LICENCE_TEXT}` at the engine root"),
        ));
    };
    // An unapproved release (its summary is still the placeholder) cannot be accepted (ADR-10345):
    // the owner's summary is legal text only the owner approves, so a placeholder must not yield an
    // acceptance anyone could carry to CI.
    refuse_placeholder(&licence, "accepted")?;
    if let Some(rec) = recorded(host)
        && rec.accepts(&licence)
        && licence.requires_acceptance
    {
        print_summary(out, &licence);
        let _ = writeln!(out, "This licence is already accepted.");
        if let Some(id) = &rec.receipt {
            let _ = writeln!(out, "receipt {id}");
        }
        return Ok(EXIT_OK);
    }
    if !licence.requires_acceptance {
        let rec = LicenceRecord {
            licence_version: licence.version.clone(),
            sha256: licence.sha256.clone(),
            accepted_at: seconds_now(),
            how: HOW_NOT_REQUIRED.into(),
            via: None,
            receipt: None,
        };
        save_record(host, &rec)?;
        print_summary(out, &licence);
        if json {
            let _ = writeln!(
                out,
                "{}",
                json!({"requires_acceptance": false, "record": rec.to_value()})
            );
        } else {
            let _ = writeln!(out, "This release needs no acceptance (recorded).");
        }
        return Ok(EXIT_OK);
    }
    if host.env(RECORD_ENV).is_some() || !terminal {
        return Err(SetupError::new(
            "licence_needs_user",
            "this release needs a person to accept it in a terminal",
            "run `regia licence accept` in a real terminal and type `I accept`, or point REGIA_LICENCE_RECORD at a record written by `regia licence export-record`",
        ));
    }
    let _ = writeln!(out, "{} (v{})", licence.title, licence.version);
    for line in &licence.summary {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(
        out,
        "Type the phrase `I accept` (without the backticks) and press Enter to accept."
    );
    let mut line = String::new();
    let _ = read_line(stdin, &mut line);
    if line.trim() != "I accept" {
        return Err(SetupError::new(
            "licence_needs_user",
            "the acceptance phrase was not typed exactly",
            "run `regia licence accept` again and type `I accept` (without the backticks) exactly",
        ));
    }
    let receipt = receipt();
    let rec = LicenceRecord {
        licence_version: licence.version.clone(),
        sha256: licence.sha256.clone(),
        accepted_at: seconds_now(),
        how: HOW_TERMINAL.into(),
        via: None,
        receipt: Some(receipt.clone()),
    };
    save_record(host, &rec)?;
    if json {
        let _ = writeln!(
            out,
            "{}",
            json!({"accepted": true, "how": HOW_TERMINAL, "receipt": receipt, "record": rec.to_value()})
        );
    } else {
        let _ = writeln!(out, "Accepted. Receipt {receipt}");
    }
    Ok(EXIT_OK)
}

/// Seconds since the Unix epoch (the state file's clock).
fn seconds_now() -> u64 {
    super::setup::state::now()
}

/// Reads one line (a terminal's acceptance phrase) from `reader` into `out`.
fn read_line(reader: &mut dyn std::io::Read, out: &mut String) -> std::io::Result<usize> {
    let mut byte = [0u8; 1];
    let mut count = 0;
    loop {
        let n = reader.read(&mut byte)?;
        if n == 0 {
            break;
        }
        count += 1;
        if byte[0] == b'\n' {
            break;
        }
        out.push(byte[0] as char);
    }
    Ok(count)
}

/// `regia licence export-record`: writes the acceptance record in force, for CI to point
/// `REGIA_LICENCE_RECORD` at. Errors with `licence_not_accepted` when this release needs an
/// acceptance none is recorded.
fn export_record(
    out_path: Option<&Path>,
    host: &dyn Host,
    engine: Option<PathBuf>,
    out: &mut dyn std::io::Write,
) -> Result<u8, SetupError> {
    let Some(licence) = find_licence(host, engine)? else {
        return Err(SetupError::new(
            "licence_not_found",
            format!("no `{LICENCE_FILE}` in any engine folder"),
            format!("ship `{LICENCE_FILE}` (schema 1) beside `{LICENCE_TEXT}` at the engine root"),
        ));
    };
    // A record is what a headless machine is told to trust: never mint one for an unapproved
    // release, `not_required` included (ADR-10778).
    refuse_placeholder(&licence, "exported")?;
    let record = match recorded(host) {
        Some(rec) if rec.accepts(&licence) => rec,
        _ if !licence.requires_acceptance => LicenceRecord {
            licence_version: licence.version.clone(),
            sha256: licence.sha256.clone(),
            accepted_at: seconds_now(),
            how: HOW_NOT_REQUIRED.into(),
            via: None,
            receipt: None,
        },
        _ => {
            return Err(SetupError::new(
                "licence_not_accepted",
                "this release's licence is not accepted",
                "run `regia licence accept` in a terminal, then export the record",
            ));
        }
    };
    let bytes = serde_json::to_string_pretty(&record)
        .unwrap_or_default()
        .into_bytes();
    match out_path {
        Some(path) => super::setup::state::write_atomic(path, &bytes).map_err(|err| {
            SetupError::new(
                "licence_write_failed",
                format!("cannot write the licence record to {}: {err}", path.display()),
                "check the output folder is writable and has space",
            )
        })?,
        None => {
            let _ = out.write_all(&bytes);
            let _ = writeln!(out);
        }
    }
    Ok(EXIT_OK)
}

/// Stores `record` as the state file's `licence` object, atomically.
///
/// # Errors
///
/// `setup_state_unreadable` or `setup_state_write_failed` from the state file; `config_dir_unresolved`
/// or `config_dir_remote` when there is no folder for it.
pub fn save_record(host: &dyn Host, record: &LicenceRecord) -> Result<(), SetupError> {
    let config = host.config_dir()?;
    let mut state = SetupState::load(&config)?;
    state.licence = Some(record.to_value());
    state.save(&config)
}

/// A short random-looking id printed after a terminal acceptance (not a security token).
fn receipt() -> String {
    let seed = format!("{}:{:x}", std::process::id(), seconds_now());
    blake3::hash(seed.as_bytes()).to_hex().to_string()[..16].to_string()
}

/// Whether `engine`'s licence is accepted: a record in the state file accepts it and its hash is
/// unchanged. Safe for `regia_cli` and the editor to call before a UI or a headless run.
/// Editor/headless-gate hook; no editor code consumes it yet.
#[allow(dead_code)]
pub fn is_accepted(host: &dyn Host, engine: Option<PathBuf>) -> bool {
    let Some(licence) = find_licence(host, engine).ok().flatten() else {
        return false;
    };
    recorded(host).is_some_and(|r| r.accepts(&licence))
}

/// Whether the recorded acceptance's hash differs from the current licence's (`licence_changed`).
/// Editor/boot hook; the boot invokes it when the record hash mismatch is surfaced.
#[allow(dead_code)]
pub fn licence_changed(host: &dyn Host, engine: Option<PathBuf>) -> bool {
    let Some(licence) = find_licence(host, engine).ok().flatten() else {
        return false;
    };
    recorded(host).is_some_and(|r| r.sha256 != licence.sha256)
}

/// The `regia package` gate for a release licence: refuses to ship `engine_root` when its
/// `licence.ron` is present and its summary is still the placeholder, so an unapproved release is
/// never packaged (ADR-10330, ADR-10345).
///
/// An engine root with no `licence.ron` is not gated (there is no release licence to refuse); a
/// `licence.ron` that exists but does not parse is surfaced, never masked.
///
/// # Errors
///
/// `licence_unreadable` when `licence.ron` exists but cannot be read, `licence_parse_failed` when
/// it does not parse, and `licence_placeholder_unapproved` when its summary is the placeholder.
pub fn refuse_placeholder_engine_licence(engine_root: &Path) -> Result<(), SetupError> {
    let path = engine_root.join(LICENCE_FILE);
    if !path.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&path).map_err(|err| unreadable(&path, &err))?;
    match LicenceFile::parse(&text) {
        Err(parse_err) => Err(SetupError::new(
            parse_err.code,
            format!("{}: {}", path.display(), parse_err.message),
            parse_err.fix,
        )),
        Ok(licence) if is_placeholder_summary(&licence.summary) => Err(SetupError::new(
            "licence_placeholder_unapproved",
            format!(
                "the release licence {} is still the placeholder summary `{SUMMARY_PLACEHOLDER}`; an unapproved release cannot be packaged",
                path.display()
            ),
            "the owner replaces the placeholder summary in `licence.ron` with the release's real summary before packaging",
        )),
        Ok(_) => Ok(()),
    }
}

/// Records an acceptance made outside a terminal: the editor's first-run dialog records
/// `how: "editor_dialog"`, a record file ready for CI records `via: "record_file"`.
///
/// # Errors
///
/// `licence_parse_failed`, or the state cannot be written.
/// Editor-dialog hook for the first-run dialog; no dialog calls it yet.
#[allow(dead_code)]
pub fn record_acceptance(
    host: &dyn Host,
    licence_version: &str,
    sha256: &str,
    how: &str,
    via: Option<String>,
) -> Result<(), SetupError> {
    let record = LicenceRecord {
        licence_version: licence_version.to_string(),
        sha256: sha256.to_string(),
        accepted_at: seconds_now(),
        how: how.to_string(),
        via,
        receipt: None,
    };
    save_record(host, &record)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use regia_render::gpu_select::HostAdapters;

    use super::super::setup::host::{CommandSpec, ExecOutput};
    use super::*;

    /// A fake machine: a temporary folder holding the engine and the config, an environment, and
    /// no steps beyond what a licence fixture writes.
    struct Fake {
        root: PathBuf,
        engine: RefCell<Option<PathBuf>>,
        env: BTreeMap<String, String>,
    }

    impl Fake {
        fn config_dir(&self) -> PathBuf {
            self.root.join("config/regia")
        }

        fn new(label: &str) -> Self {
            let root = regia_test_utils::unique_temp_dir(&format!("licence_{label}"));
            std::fs::create_dir_all(&root).expect("root");
            Self {
                root,
                engine: RefCell::new(None),
                env: BTreeMap::new(),
            }
        }

        /// The engine folder with `licence.ron` and `LICENSE`; its sha256 matches the text.
        fn engine(&self, requires_acceptance: bool) -> PathBuf {
            let dir = self.root.join("engine");
            std::fs::create_dir_all(&dir).expect("engine dir");
            std::fs::create_dir_all(dir.join("crates")).expect("crates dir");
            std::fs::write(dir.join("crates").join("regia"), b"").expect("engine marker");
            let text = "Regia Engine licence.\n\nThis is binding text used by the tests.\n";
            std::fs::write(dir.join(LICENCE_TEXT), text).expect("LICENSE");
            let sha = regia_pt::sha256_file_hex(&dir.join(LICENCE_TEXT)).expect("sha256");
            let summary = r#"["a short summary of the licence."]"#;
            let descriptor = format!(
                r#"(
    version: "1.1",
    title: "Regia Engine Licence Agreement",
    sha256: "{sha}",
    requires_acceptance: {requires_acceptance},
    summary: {summary},
)"#
            );
            std::fs::write(dir.join(LICENCE_FILE), descriptor).expect("licence.ron");
            *self.engine.borrow_mut() = Some(dir.clone());
            dir
        }

        fn set_env(&mut self, key: &str, value: &str) {
            self.env.insert(key.to_string(), value.to_string());
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Host for Fake {
        fn os(&self) -> &str {
            "linux"
        }
        fn arch(&self) -> &str {
            "x86_64"
        }
        fn env(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned().filter(|v| !v.is_empty())
        }
        fn os_release(&self) -> Option<String> {
            None
        }
        fn free_bytes(&self, _path: &Path) -> Option<u64> {
            None
        }
        fn adapters(&self) -> HostAdapters {
            HostAdapters::default()
        }
        fn regia_exe(&self) -> PathBuf {
            self.root.join("bin/regia")
        }
        fn config_dir(&self) -> Result<PathBuf, SetupError> {
            Ok(Fake::config_dir(self))
        }
        fn pause(&self, _seconds: u64) {}
        fn wait_background(&self, _timeout_s: u64) {}
        fn exec(&self, _cmd: &CommandSpec) -> std::io::Result<ExecOutput> {
            Ok(ExecOutput::default())
        }
    }

    fn accept_args(json: bool) -> LicenceArgs {
        LicenceArgs {
            command: Some(LicenceCommand::Accept(AcceptArgs { json })),
            summary: false,
            json,
        }
    }

    fn run(fake: &Fake, args: &LicenceArgs, stdin_text: &str, terminal: bool) -> (u8, String) {
        let engine = fake.engine.borrow().clone();
        let mut out = Vec::new();
        let mut stdin = std::io::Cursor::new(stdin_text.as_bytes());
        let code = run_with(args, fake, engine, &mut out, &mut stdin, terminal);
        (code, String::from_utf8(out).expect("utf8"))
    }

    fn is_placeholder(summary: &[String]) -> bool {
        summary.iter().all(|l| l.trim() == SUMMARY_PLACEHOLDER)
    }

    #[test]
    fn off_terminal_accept_refuses_and_writes_nothing() {
        let fake = Fake::new("off_terminal");
        fake.engine(true);
        let (code, _) = run(&fake, &accept_args(false), "", false);
        assert_eq!(code, EXIT_NEEDS_USER);
        assert!(
            !SetupState::path_in(&fake.config_dir()).exists(),
            "nothing may be recorded off a terminal"
        );
    }

    #[test]
    fn typing_i_accept_records_terminal() {
        let fake = Fake::new("type_accept");
        let engine = fake.engine(true);
        let (code, out) = run(&fake, &accept_args(false), "I accept\n", true);
        assert_eq!(code, EXIT_OK, "{out}");
        let state = SetupState::load(&fake.config_dir()).expect("state");
        let rec = state
            .licence
            .expect("record")
            .as_object()
            .expect("object")
            .clone();
        assert_eq!(rec["how"], "terminal");
        assert!(
            rec["receipt"].as_str().is_some_and(|r| !r.is_empty()),
            "a receipt is printed after the phrase"
        );
        let licence = find_licence(&fake, Some(engine))
            .expect("find licence")
            .expect("some");
        assert_eq!(rec["sha256"], licence.sha256);
        assert!(out.contains("Receipt"), "{out}");
    }

    #[test]
    fn accept_records_not_required_off_terminal() {
        let fake = Fake::new("not_required");
        fake.engine(false);
        let (code, _) = run(&fake, &accept_args(false), "", false);
        assert_eq!(code, EXIT_OK);
        let state = SetupState::load(&fake.config_dir()).expect("state");
        let how = state
            .licence
            .and_then(|v| v.get("how").cloned())
            .and_then(|v| v.as_str().map(str::to_string));
        assert_eq!(how.as_deref(), Some("not_required"));
    }

    #[test]
    fn a_record_file_pre_answer_is_refused() {
        let mut fake = Fake::new("pre_answer");
        fake.engine(true);
        fake.set_env(RECORD_ENV, "/some/record.json");
        let (code, _) = run(&fake, &accept_args(false), "I accept\n", true);
        assert_eq!(code, EXIT_NEEDS_USER);
        assert!(!SetupState::path_in(&fake.config_dir()).exists());
    }

    #[test]
    fn licence_changed_when_the_hash_differs() {
        let fake = Fake::new("changed");
        let engine = fake.engine(true);
        record_acceptance(&fake, "1.1", &"0".repeat(64), HOW_TERMINAL, None).expect("record");
        assert!(licence_changed(&fake, Some(engine)));
        assert!(!is_accepted(&fake, fake.engine.borrow().clone()));
    }

    #[test]
    fn export_record_writes_a_file_ci_accepts() {
        let fake = Fake::new("export");
        fake.engine(true);
        let (code, _) = run(&fake, &accept_args(false), "I accept\n", true);
        assert_eq!(code, EXIT_OK);
        let out = fake.root.join("record.json");
        let args = LicenceArgs {
            command: Some(LicenceCommand::ExportRecord(ExportArgs {
                out: Some(out.clone()),
            })),
            summary: false,
            json: false,
        };
        let (code, _) = run(&fake, &args, "", false);
        assert_eq!(code, EXIT_OK);
        let text = std::fs::read_to_string(&out).expect("record file");
        let rec = LicenceRecord::parse(&text).expect("parses");
        let licence = find_licence(&fake, fake.engine.borrow().clone())
            .expect("find licence")
            .expect("some");
        assert!(rec.accepts(&licence));
    }

    #[test]
    fn the_placeholder_summary_is_unapproved_and_a_real_one_is() {
        let placeholder = LicenceFile {
            version: "1.1".into(),
            title: "Regia Engine Licence Agreement".into(),
            sha256: "0".repeat(64),
            requires_acceptance: true,
            summary: vec![SUMMARY_PLACEHOLDER.to_string()],
        };
        assert!(
            is_placeholder(&placeholder.summary),
            "a release whose summary is the placeholder must be refused"
        );
        let real = LicenceFile {
            summary: vec!["Regia Engine is licensed under the MPL 2.0.".to_string()],
            ..placeholder
        };
        assert!(!is_placeholder(&real.summary));
    }

    #[test]
    fn the_engine_licence_ron_matches_license_md_hash() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let descriptor = std::fs::read_to_string(root.join(LICENCE_FILE)).expect("licence.ron");
        let licence = LicenceFile::parse(&descriptor).expect("licence.ron parses");
        let sha = regia_pt::sha256_file_hex(&root.join(LICENCE_TEXT)).expect("LICENSE sha256");
        assert_eq!(licence.sha256, sha, "{LICENCE_FILE} sha256 must equal LICENSE");
    }

    /// ADR-10225 item 9, ADR-10811: the engine's own descriptor is the MPL-2.0, asks no one to
    /// accept it, and carries an approved summary, so `regia package` of the engine workspace
    /// passes the placeholder gate.
    #[test]
    fn the_engine_licence_is_the_mpl_and_needs_no_acceptance() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let descriptor = std::fs::read_to_string(root.join(LICENCE_FILE)).expect("licence.ron");
        let licence = LicenceFile::parse(&descriptor).expect("licence.ron parses");
        assert!(!licence.requires_acceptance, "{descriptor}");
        assert!(
            licence.title.contains("Mozilla Public License 2.0"),
            "{descriptor}"
        );
        assert!(!is_placeholder_summary(&licence.summary), "{descriptor}");
        let text = std::fs::read_to_string(root.join(LICENCE_TEXT)).expect("LICENSE");
        assert!(text.starts_with("Mozilla Public License Version 2.0"));
        refuse_placeholder_engine_licence(&root).expect("the engine workspace packages through the gate");
    }

    // Three edge-case proofs, each guarded by an ADR-10345 note.

    /// A write failure of `regia licence export-record --out` must be reported as a write
    /// failure, never as a parse error. `export_record` maps a failed `write_atomic` to
    /// `licence_parse_failed`, which misleads the user and any CI that switches on `code`.
    #[test]
    fn export_record_write_failure_is_not_a_parse_error() {
        let fake = Fake::new("export_write_err");
        fake.engine(true);
        let (code, _) = run(&fake, &accept_args(false), "I accept\n", true);
        assert_eq!(code, EXIT_OK);
        // `blocker` is a regular file, so `blocker/child/record.json` cannot be created and the
        // write (create_dir_all on a non-directory parent) must fail.
        let blocker = fake.root.join("blocker");
        std::fs::write(&blocker, b"x").expect("write blocker file");
        let out = blocker.join("child").join("record.json");
        let args = LicenceArgs {
            command: Some(LicenceCommand::ExportRecord(ExportArgs { out: Some(out) })),
            summary: false,
            json: true,
        };
        let (code, text) = run(&fake, &args, "", false);
        assert_eq!(code, EXIT_FAILED, "write failure must exit failed: {text}");
        assert!(
            !text.contains("licence_parse_failed"),
            "a record write failure must not be reported as a parse error: {text}"
        );
    }

    /// `regia licence status` must not mask a malformed `licence.ron`. `show`/`accept`/`export`
    /// all propagate `licence_parse_failed`; `status` swallows it with `.ok().flatten()` and lies
    /// that the release has no licence (`licence_version: "none"`, exit 0).
    #[test]
    fn status_reports_a_parse_error_for_a_malformed_licence() {
        let fake = Fake::new("status_parse_err");
        let engine = fake.engine(true);
        std::fs::write(engine.join(LICENCE_FILE), "not a licence descriptor").expect("write");
        let args = LicenceArgs {
            command: Some(LicenceCommand::Status(StatusArgs { json: true })),
            summary: false,
            json: true,
        };
        let (code, text) = run(&fake, &args, "", false);
        assert_eq!(
            code, EXIT_FAILED,
            "status must surface a licence.ron parse error, not pretend there is none: {text}"
        );
        assert!(
            text.contains("licence_parse_failed"),
            "status must report licence_parse_failed for a malformed licence.ron: {text}"
        );
    }

    /// The owner's summary is legal text; a release whose summary is still the placeholder is
    /// unapproved and must be refused (the brief: "a placeholder is expected and packaging must
    /// refuse it"). Neither packaging nor `regia licence accept` refuses it today, so a placeholder
    /// release is silently accepted.
    #[test]
    fn accept_refuses_the_unapproved_placeholder_summary() {
        let fake = Fake::new("placeholder_refused");
        let dir = fake.root.join("engine");
        std::fs::create_dir_all(dir.join("crates")).expect("crates dir");
        std::fs::write(dir.join("crates").join("regia"), b"").expect("engine marker");
        let text = "Regia Engine licence.\n";
        std::fs::write(dir.join(LICENCE_TEXT), text).expect("LICENSE");
        let sha = regia_pt::sha256_file_hex(&dir.join(LICENCE_TEXT)).expect("sha256");
        let descriptor = format!(
            r#"(
    version: "1.1",
    title: "Regia Engine Licence Agreement",
    sha256: "{sha}",
    requires_acceptance: true,
    summary: ["{SUMMARY_PLACEHOLDER}"],
)"#
        );
        std::fs::write(dir.join(LICENCE_FILE), descriptor).expect("licence.ron");
        *fake.engine.borrow_mut() = Some(dir.clone());
        let (code, out) = run(&fake, &accept_args(false), "I accept\n", true);
        assert_ne!(
            code, EXIT_OK,
            "an unapproved release (placeholder summary) must not be accepted: {out}"
        );
    }

    // Edge-case proofs of ADR-10778; do not weaken them.

    /// Args of `regia licence status --json`, as the `regia` binary parses that argv: the
    /// subcommand `json` flag is set and the parent `LicenceArgs.json` flag stays false. `Cli` is
    /// private to the `regia` binary, and integration tests compile this module without it, so
    /// this helper rebuilds that split instead of calling `try_parse_from`. `run_with` reports
    /// errors from the parent flag, so stdout stays empty (ADR-10778).
    fn status_subcommand_json_args() -> LicenceArgs {
        LicenceArgs {
            command: Some(LicenceCommand::Status(StatusArgs { json: true })),
            summary: false,
            json: false,
        }
    }

    /// Args of `regia licence accept --json`. Same parent/child split as status.
    fn accept_subcommand_json_args() -> LicenceArgs {
        LicenceArgs {
            command: Some(LicenceCommand::Accept(AcceptArgs { json: true })),
            summary: false,
            json: false,
        }
    }

    fn status_json_args() -> LicenceArgs {
        LicenceArgs {
            command: Some(LicenceCommand::Status(StatusArgs { json: true })),
            summary: false,
            json: true,
        }
    }

    /// Engine folder whose `summary` is the RON array `summary_ron` (brackets included).
    fn engine_with_summary(fake: &Fake, requires_acceptance: bool, summary_ron: &str) -> PathBuf {
        let dir = fake.root.join("engine");
        std::fs::create_dir_all(dir.join("crates")).expect("crates dir");
        std::fs::write(dir.join("crates").join("regia"), b"").expect("engine marker");
        let text = "Regia Engine licence.\n";
        std::fs::write(dir.join(LICENCE_TEXT), text).expect("LICENSE.md");
        let sha = regia_pt::sha256_file_hex(&dir.join(LICENCE_TEXT)).expect("sha256");
        let descriptor = format!(
            "(\n    version: \"1.1\",\n    title: \"Regia Engine Licence Agreement\",\n    \
             sha256: \"{sha}\",\n    requires_acceptance: {requires_acceptance},\n    \
             summary: {summary_ron},\n)\n"
        );
        std::fs::write(dir.join(LICENCE_FILE), descriptor).expect("licence.ron");
        *fake.engine.borrow_mut() = Some(dir.clone());
        dir
    }

    /// `regia licence status --json` sets the status flag, not the parent flag. A parse error
    /// must still be the JSON object whose `code` is `licence_parse_failed` on stdout. `run_with`
    /// reports errors from the parent flag, so this argv prints text on stderr and nothing on
    /// stdout (ADR-10778).
    #[test]
    fn review_g_status_json_subcommand_prints_the_parse_error() {
        let args = status_subcommand_json_args();
        assert!(
            !args.json,
            "the documented argv leaves the parent --json flag false"
        );
        match &args.command {
            Some(LicenceCommand::Status(status)) => assert!(status.json),
            other => panic!("expected status, got {other:?}"),
        }
        let fake = Fake::new("review_g_status_json");
        let engine = fake.engine(true);
        std::fs::write(engine.join(LICENCE_FILE), "not a licence descriptor").expect("write");
        let (code, text) = run(&fake, &args, "", false);
        assert_eq!(code, EXIT_FAILED, "{text}");
        assert!(
            text.contains("\"code\"") && text.contains("licence_parse_failed"),
            "stdout of `regia licence status --json` must be the JSON error object: {text}"
        );
    }

    /// Same hole on the new placeholder refusal: `regia licence accept --json` must print
    /// `licence_placeholder_unapproved` on stdout (ADR-10778).
    #[test]
    fn review_g_accept_json_subcommand_prints_the_placeholder_refusal() {
        let args = accept_subcommand_json_args();
        assert!(
            !args.json,
            "the documented argv leaves the parent --json flag false"
        );
        match &args.command {
            Some(LicenceCommand::Accept(accept)) => assert!(accept.json),
            other => panic!("expected accept, got {other:?}"),
        }
        let fake = Fake::new("review_g_accept_json");
        engine_with_summary(&fake, true, &format!("[\"{SUMMARY_PLACEHOLDER}\"]"));
        let (code, text) = run(&fake, &args, "I accept\n", true);
        assert_eq!(code, EXIT_FAILED, "{text}");
        assert!(
            text.contains("\"code\"") && text.contains("licence_placeholder_unapproved"),
            "stdout of `regia licence accept --json` must be the JSON error object: {text}"
        );
    }

    /// A present `licence.ron` that is only whitespace is not "no licence". `find_licence` skips
    /// it before parse, so `status` exits 0 and reports a later engine candidate (on a checkout,
    /// the repo descriptor). The package gate parse-fails the same bytes (ADR-10778).
    #[test]
    fn review_g_status_reports_a_blank_licence_file_as_a_parse_error() {
        let fake = Fake::new("review_g_blank");
        let engine = fake.engine(true);
        std::fs::write(engine.join(LICENCE_FILE), " \n\t\n").expect("blank licence.ron");
        let (code, text) = run(&fake, &status_json_args(), "", false);
        assert_eq!(
            code, EXIT_FAILED,
            "a blank licence.ron must be a parse error, not a later candidate: {text}"
        );
        assert!(
            text.contains("licence_parse_failed"),
            "a blank licence.ron must be licence_parse_failed: {text}"
        );
        assert!(
            !text.contains("\"licence_version\":\"none\""),
            "status must not report version none for a blank descriptor: {text}"
        );
    }

    /// A `licence.ron` that exists but cannot be read is `licence_unreadable` on the package
    /// gate. `status` skips it and exits 0 with a later candidate (ADR-10778). Unix mode bits;
    /// the build hosts are not root.
    #[cfg(unix)]
    #[test]
    fn review_g_status_reports_an_unreadable_licence_file() {
        use std::os::unix::fs::PermissionsExt;
        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&self.0) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o644);
                    let _ = std::fs::set_permissions(&self.0, perms);
                }
            }
        }

        let fake = Fake::new("review_g_unreadable");
        let engine = fake.engine(true);
        let path = engine.join(LICENCE_FILE);
        let _restore = RestoreMode(path.clone());
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&path, perms).expect("chmod");
        assert!(
            std::fs::read_to_string(&path).is_err(),
            "mode 0o000 must be unreadable (this proof does not run as root)"
        );
        let (code, text) = run(&fake, &status_json_args(), "", false);
        assert_eq!(
            code, EXIT_FAILED,
            "an unreadable licence.ron must be licence_unreadable, not a later candidate: {text}"
        );
        assert!(
            text.contains("licence_unreadable"),
            "status must report licence_unreadable, matching the package gate: {text}"
        );
    }

    /// `["(owner to write)", ""]` is still the unapproved placeholder. `Iterator::all` is false
    /// as soon as one line differs, so `accept` records an acceptance (ADR-10778). An empty
    /// summary stays unapproved too: it is not owner-written legal text.
    #[test]
    fn review_g_accept_refuses_a_placeholder_summary_with_a_blank_line() {
        assert!(
            is_placeholder_summary(&[]),
            "an empty summary must stay unapproved (do not narrow `all` with `!is_empty()` alone)"
        );
        let fake = Fake::new("review_g_blank_line");
        engine_with_summary(&fake, true, &format!("[\"{SUMMARY_PLACEHOLDER}\", \"\"]"));
        let (code, out) = run(&fake, &accept_args(true), "I accept\n", true);
        assert_eq!(code, EXIT_FAILED, "{out}");
        assert!(
            out.contains("licence_placeholder_unapproved"),
            "a trailing blank line must not approve the placeholder: {out}"
        );
        let recorded = SetupState::load(&fake.config_dir())
            .ok()
            .and_then(|state| state.licence);
        assert!(recorded.is_none(), "no acceptance may be stored: {recorded:?}");
    }

    /// `accept` refuses a placeholder even when acceptance is not required. `export-record`
    /// skips that check and writes `how: "not_required"`, which is the record a later headless
    /// machine is told to trust (ADR-10778).
    #[test]
    fn review_g_export_record_refuses_a_not_required_placeholder_summary() {
        let fake = Fake::new("review_g_export_placeholder");
        engine_with_summary(&fake, false, &format!("[\"{SUMMARY_PLACEHOLDER}\"]"));
        let out_path = fake.root.join("record.json");
        let args = LicenceArgs {
            command: Some(LicenceCommand::ExportRecord(ExportArgs {
                out: Some(out_path.clone()),
            })),
            summary: false,
            json: true,
        };
        let (code, text) = run(&fake, &args, "", false);
        assert_eq!(code, EXIT_FAILED, "{text}");
        assert!(
            text.contains("licence_placeholder_unapproved"),
            "export-record must not mint a record for a placeholder summary: {text}"
        );
        assert!(
            !out_path.is_file(),
            "no record file may be written for an unapproved summary"
        );
    }

    /// The agent page and the shipped descriptor still say a test is what refuses the
    /// placeholder. `accept` and `regia package` refuse it now (ADR-10778).
    #[test]
    fn review_g_docs_say_accept_and_package_refuse_a_placeholder_summary() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let page = std::fs::read_to_string(root.join("book/agents/onboarding.md")).expect("book");
        let start = page.find("## The licence").expect("licence section");
        let rest = &page[start..];
        let end = rest.find("## Connecting").expect("connecting section");
        let section = &rest[..end];
        assert!(
            !section.contains("refused by a test"),
            "the licence section still says the placeholder is only refused by a test"
        );
        assert!(
            section.contains("`regia package`") && section.contains("placeholder"),
            "the licence section must say `regia package` refuses a placeholder summary"
        );
        let descriptor = std::fs::read_to_string(root.join(LICENCE_FILE)).expect("licence.ron");
        assert!(
            !descriptor.contains("refused by a test"),
            "licence.ron still says a placeholder summary is only refused by a test"
        );
    }

    /// ADR-10864. The rebase appended an MPL outcome to spec 125 § 8 (Q2 asks nothing; the binding
    /// text is `LICENSE`) and left the operational script that the outcome contradicts. ADR-10225
    /// item 9: nothing asks anyone to accept a licence, and `LICENSE.md` is gone. Do not weaken
    /// this test; update the question row, the "Setting Regia up" script and Appendix B so they
    /// agree with that outcome.
    #[test]
    fn review_g2_spec_script_still_asks_the_user_to_accept_the_mpl() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let spec =
            std::fs::read_to_string(root.join("docs/specs/125-agent-onboarding.md")).expect("spec 125");
        let q2 = spec
            .lines()
            .find(|line| line.contains("| Q2 |") && line.contains("`licence`"))
            .expect("Q2 licence row");
        assert!(
            !q2.contains("ask whether the user agrees") && !q2.contains("Stop here if they decline"),
            "Q2 still gates setup on the user's agreement, against the MPL outcome: {q2}"
        );
        assert!(
            !spec.contains("ask whether the user agrees. If not, stop."),
            "the Setting Regia up script still stops setup when the user declines"
        );
        assert!(
            !spec.contains("Do you agree?"),
            "Appendix B still shows the assistant asking the user to agree to the licence"
        );
        assert!(
            !spec.contains("The release carries `LICENSE.md`"),
            "§ 8 still says the release carries LICENSE.md; ADR-10225 replaced that file with LICENSE"
        );
    }

    /// ADR-10864. `licence_not_found`'s fix on the agent page still names `LICENSE.md`. The code's
    /// fix string and the same page's licence section name `LICENSE`.
    #[test]
    fn review_g2_not_found_fix_names_license_md() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let page = std::fs::read_to_string(root.join("book/agents/setup.md")).expect("setup.md");
        let row = page
            .lines()
            .find(|line| line.contains("| `licence_not_found` |"))
            .expect("licence_not_found row");
        assert!(
            !row.contains("LICENSE.md"),
            "the fix still tells the assistant to ship licence.ron beside LICENSE.md: {row}"
        );
        assert!(
            row.contains("`LICENSE`"),
            "the fix must name LICENSE, the MPL text: {row}"
        );
    }

    #[test]
    fn kib_setup_install_automation_licence_summary_and_package_gate() {
        // 1. Repository root licence.ron has an approved non-placeholder MPL-2.0 summary matching
        // LICENSE SHA-256 and passes the packaging release gate.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        let text = std::fs::read_to_string(root.join(LICENCE_FILE)).expect("read root licence.ron");
        let descriptor = LicenceFile::parse(&text).expect("root licence.ron parses");
        assert!(!descriptor.requires_acceptance);
        assert!(
            !is_placeholder_summary(&descriptor.summary),
            "engine licence.ron must not carry the placeholder summary: {:?}",
            descriptor.summary
        );
        let license_sha = regia_pt::sha256_file_hex(&root.join("LICENSE")).expect("LICENSE sha256");
        assert_eq!(
            descriptor.sha256.to_ascii_lowercase(),
            license_sha.to_ascii_lowercase(),
            "licence.ron sha256 must match LICENSE"
        );
        refuse_placeholder_engine_licence(&root)
            .expect("approved root licence.ron must pass the package gate");

        // 2. Sandboxed placeholder licence.ron is refused by both the package gate and licence accept.
        let fake = Fake::new("kib_licence_placeholder");
        let engine_dir = engine_with_summary(&fake, false, &format!("[\"{SUMMARY_PLACEHOLDER}\"]"));
        let err = refuse_placeholder_engine_licence(&engine_dir)
            .expect_err("placeholder summary must be refused by package gate");
        assert_eq!(err.code, "licence_placeholder_unapproved", "{err}");
        let (code, out) = run(&fake, &accept_args(true), "", false);
        assert_eq!(code, EXIT_FAILED, "{out}");
        assert!(out.contains("licence_placeholder_unapproved"), "{out}");
    }
}
