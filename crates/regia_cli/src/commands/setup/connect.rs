// SPDX-License-Identifier: MPL-2.0
//! `regia setup connect` and the `connect` setup step (spec 125 §§ 5.3, 6.3, 6.6; ADR-13679).
//!
//! Writes the project's MCP client entry (byte-preserving merge on `<project>/.mcp.json` for
//! project-scope MCP files, keeping sibling servers byte-for-byte in order) and the mode's
//! permission profile in `<project>/.regia/agent.toml` (`copilot` or `orchestrate`), or prints the
//! snippet for `generic-stdio` / `generic-http`. `--remove` removes only the `"regia"` MCP entry
//! and resets `.regia/agent.toml` to the default profile.
//!
//! The `.codex` client, the `.gemini` client and VS Code write the project file their docs name (ADR-16420). `--scope user`
//! writes the user file. `--dry-run` prints a diff and writes nothing. `--vscode-legacy` writes the
//! older workspace file. An overwrite copies the current file to `<name>.bak` first.

use std::path::{Path, PathBuf};

use clap::Args;
use serde_json::{Map, Value, json};

use super::answers::{Answers, CLIENTS};
use super::host::Host;
use super::state::{SetupState, write_atomic};
use super::steps::{Consent, Ctx, Installed, StepView, project_dir};
use super::{EXIT_FAILED, EXIT_NEEDS_USER, EXIT_OK, EXIT_USAGE, SETUP_SCHEMA, SetupError};

/// Arguments of `regia setup connect`.
#[derive(Debug, Clone, Args)]
pub struct ConnectArgs {
    /// Game project directory (`Regia.toml` folder). Defaults to the setup answers' project path.
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// Assistant client id (one of `answers::CLIENTS`).
    #[arg(long)]
    pub client: Option<String>,
    /// Working mode: `local`, `copilot` or `orchestrate`.
    #[arg(long)]
    pub mode: Option<String>,
    /// Disconnect: remove only the `regia` entry and reset `.regia/agent.toml`.
    #[arg(long)]
    pub remove: bool,
    /// With --remove, also turn the seat off.
    #[arg(long, value_parser = ["off"], requires = "remove")]
    pub seat: Option<String>,
    /// The user already agreed to writing the client file and `.regia/agent.toml`.
    #[arg(long)]
    pub yes: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// `project` (default) writes the client's project file. `user` writes the documented user
    /// file. `~` is the home directory (`USERPROFILE` on Windows).
    #[arg(long, value_name = "SCOPE", default_value = "project")]
    pub scope: String,
    /// Print the diff and write nothing. No backup and no consent prompt.
    #[arg(long)]
    pub dry_run: bool,
    /// Write the older editor-managed VS Code file (`.vscode/mcp.json`, top-level `servers`).
    /// Deprecated: the vendor announced removal for 2027-02. Applies only to `--client vscode`
    /// with `--scope project`.
    #[arg(long)]
    pub vscode_legacy: bool,
}

/// Flags that change where a documented client writes (ADR-16420).
struct ConnectOpts {
    scope: super::client_config::ClientScope,
    dry_run: bool,
    vscode_legacy: bool,
}

impl ConnectOpts {
    fn project() -> Self {
        Self {
            scope: super::client_config::ClientScope::Project,
            dry_run: false,
            vscode_legacy: false,
        }
    }
}

fn io_failed(path: &Path, err: std::io::Error, writing: bool) -> SetupError {
    SetupError::new(
        "setup_step_failed",
        format!(
            "cannot {} {}: {err}",
            if writing { "write" } else { "read" },
            path.display()
        ),
        "check the file's permissions",
    )
}

/// Writes `bytes` unless they already match the file. An overwrite copies the current file to
/// `<name>.bak` first. A dry run returns the diff and writes nothing.
fn commit_bytes(path: &Path, bytes: &[u8], dry_run: bool) -> Result<Option<String>, SetupError> {
    let current = if path.is_file() {
        Some(std::fs::read(path).map_err(|err| io_failed(path, err, false))?)
    } else {
        None
    };
    let before = current
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let after = std::str::from_utf8(bytes).unwrap_or("");
    if dry_run {
        return Ok(Some(super::client_config::unified_diff(path, before, after)));
    }
    if let Some(cur) = &current {
        if cur.as_slice() == bytes {
            return Ok(None);
        }
        let bak = super::client_config::backup_path(path);
        std::fs::copy(path, &bak).map_err(|err| io_failed(&bak, err, true))?;
    }
    write_atomic(path, bytes).map_err(|err| io_failed(path, err, true))?;
    Ok(None)
}

/// Permissions granted by `.regia/agent.toml` for each mode (spec 125 §§ 3.2, 3.3).
pub fn mode_permissions(mode: &str) -> Option<&'static [&'static str]> {
    match mode {
        "copilot" => Some(&["read", "play", "edit_scene"]),
        "orchestrate" => Some(&["read", "play", "edit_scene", "assets", "build"]),
        "local" => Some(&["read", "edit_scene", "assets", "play"]),
        _ => None,
    }
}

/// Renders `.regia/agent.toml` for `mode` (`copilot`, `orchestrate`, or `local` default).
pub(super) fn render_agent_toml(mode: &str) -> Result<String, SetupError> {
    let Some(perms) = mode_permissions(mode) else {
        return Err(SetupError::new(
            "setup_answer_invalid",
            format!("`{mode}` is not a valid connect mode"),
            "use `--mode copilot` or `--mode orchestrate`",
        ));
    };
    let list = perms
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let header = if mode == "local" {
        "# Default Regia agent permissions profile (reset by `regia setup connect --remove`)."
    } else {
        "# Regia agent permissions profile (managed by `regia setup connect`)."
    };
    Ok(format!("{header}\nread_only = false\npermissions = [{list}]\n"))
}

/// Builds the JSON object for the `"regia"` MCP server entry (spec 125 § 5.3).
fn regia_mcp_entry(regia_exe: &Path, project: &Path) -> Value {
    json!({
        "command": regia_exe.display().to_string(),
        "args": ["mcp", "--project", project.display().to_string()],
    })
}

/// Builds a fresh `.mcp.json` containing only the `"regia"` server.
fn fresh_mcp_json(regia_exe: &Path, project: &Path) -> String {
    let entry = regia_mcp_entry(regia_exe, project);
    let doc = json!({
        "mcpServers": {
            "regia": entry,
        }
    });
    let mut text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into());
    text.push('\n');
    text
}

/// One entry's byte spans inside a JSON object (`{ ... }`).
#[derive(Debug, Clone)]
struct JsonEntry {
    key: String,
    key_start: usize,
    val_start: usize,
    val_end: usize,
}

/// Finds the byte span of a JSON string starting at `start` (which points at `"`), returning
/// `(end_exclusive, decoded_string)`.
fn scan_json_string(bytes: &[u8], start: usize) -> Option<(usize, String)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => {
                let slice = std::str::from_utf8(&bytes[start..=i]).ok()?;
                let decoded: String = serde_json::from_str(slice).ok()?;
                return Some((i + 1, decoded));
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

/// Skips one JSON value starting at `start`, returning the exclusive end byte offset.
fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    let i = skip_ws(bytes, start);
    let &ch = bytes.get(i)?;
    match ch {
        b'"' => scan_json_string(bytes, i).map(|(end, _)| end),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut cur = i;
            while cur < bytes.len() {
                match bytes[cur] {
                    b'"' => {
                        let (end, _) = scan_json_string(bytes, cur)?;
                        cur = end;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        cur += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        cur += 1;
                        if depth == 0 {
                            return Some(cur);
                        }
                    }
                    _ => cur += 1,
                }
            }
            None
        }
        _ => {
            let mut cur = i;
            while cur < bytes.len()
                && !matches!(bytes[cur], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                cur += 1;
            }
            (cur > i).then_some(cur)
        }
    }
}

/// Scans top-level key/value entries of the JSON object whose opening `{` is at `open_brace`.
/// Returns `(entries, close_brace_index)`.
fn scan_object(bytes: &[u8], open_brace: usize) -> Option<(Vec<JsonEntry>, usize)> {
    if bytes.get(open_brace) != Some(&b'{') {
        return None;
    }
    let mut entries = Vec::new();
    let mut i = skip_ws(bytes, open_brace + 1);
    if bytes.get(i) == Some(&b'}') {
        return Some((entries, i));
    }
    loop {
        let key_start = i;
        let (key_end, key) = scan_json_string(bytes, key_start)?;
        i = skip_ws(bytes, key_end);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        let val_start = skip_ws(bytes, i + 1);
        let val_end = skip_json_value(bytes, val_start)?;
        entries.push(JsonEntry {
            key,
            key_start,
            val_start,
            val_end,
        });
        i = skip_ws(bytes, val_end);
        match bytes.get(i) {
            Some(&b',') => {
                i = skip_ws(bytes, i + 1);
            }
            Some(&b'}') => return Some((entries, i)),
            _ => return None,
        }
    }
}

fn line_indent(text: &str, byte_pos: usize) -> String {
    let prefix = &text[..byte_pos];
    let line_start = prefix.rfind('\n').map_or(0, |n| n + 1);
    prefix[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn unparsable(path: &Path, detail: impl std::fmt::Display) -> SetupError {
    SetupError::new(
        "connect_config_unparsable",
        format!("{} is not a valid MCP JSON object: {detail}", path.display()),
        "fix the JSON syntax in .mcp.json (nothing was written), then run connect again",
    )
}

/// Splices or replaces `"regia"` inside `"mcpServers"` of `existing` JSON text while keeping all
/// other keys and servers byte-for-byte in their original order (spec 125 § 5.3).
///
/// # Errors
///
/// `connect_config_unparsable` when `existing` is not valid JSON or has a non-object root or
/// non-object `"mcpServers"`.
pub fn splice_mcp_json(
    existing: &str,
    path: &Path,
    regia_exe: &Path,
    project: &Path,
) -> Result<String, SetupError> {
    let entry_json =
        serde_json::to_string(&regia_mcp_entry(regia_exe, project)).unwrap_or_else(|_| "{}".into());
    let fresh = fresh_mcp_json(regia_exe, project);
    splice_named_json(existing, path, "mcpServers", "regia", &entry_json, &fresh)
}

/// Splices `server_name` inside the object `servers_key`, keeping every other key byte-for-byte
/// in its original order. `fresh` replaces a root object that has no keys (the Claude Code
/// pretty-printed document). `entry_json` is one JSON value.
///
/// # Errors
///
/// `connect_config_unparsable` when `existing` is not a JSON object or `servers_key` is not an
/// object. Nothing is written by this function.
pub(crate) fn splice_named_json(
    existing: &str,
    path: &Path,
    servers_key: &str,
    server_name: &str,
    entry_json: &str,
    fresh: &str,
) -> Result<String, SetupError> {
    let parsed: Value = serde_json::from_str(existing).map_err(|err| unparsable(path, err))?;
    let Some(root_obj) = parsed.as_object() else {
        return Err(unparsable(path, "root value must be a JSON object"));
    };
    if let Some(servers) = root_obj.get(servers_key)
        && !servers.is_object()
    {
        return Err(unparsable(path, format!("`{servers_key}` must be a JSON object")));
    }

    let bytes = existing.as_bytes();
    let root_open = skip_ws(bytes, 0);
    let (root_entries, root_close) =
        scan_object(bytes, root_open).ok_or_else(|| unparsable(path, "malformed root object"))?;

    let result = if let Some(servers_entry) = root_entries.iter().find(|e| e.key == servers_key) {
        let (servers, servers_close) = scan_object(bytes, servers_entry.val_start)
            .ok_or_else(|| unparsable(path, format!("malformed {servers_key} object")))?;
        if let Some(regia_entry) = servers.iter().find(|e| e.key == server_name) {
            let mut out = String::with_capacity(existing.len() + entry_json.len());
            out.push_str(&existing[..regia_entry.val_start]);
            out.push_str(entry_json);
            out.push_str(&existing[regia_entry.val_end..]);
            out
        } else if let Some(last) = servers.last() {
            let indent = line_indent(existing, last.key_start);
            let sep = if existing[servers_entry.val_start..servers_close].contains('\n') {
                format!(",\n{indent}\"{server_name}\": {entry_json}")
            } else {
                format!(", \"{server_name}\": {entry_json}")
            };
            let mut out = String::with_capacity(existing.len() + sep.len());
            out.push_str(&existing[..last.val_end]);
            out.push_str(&sep);
            out.push_str(&existing[last.val_end..]);
            out
        } else {
            let indent = line_indent(existing, servers_entry.key_start);
            let inner = format!("\n{indent}  \"{server_name}\": {entry_json}\n{indent}");
            let mut out = String::with_capacity(existing.len() + inner.len());
            out.push_str(&existing[..servers_entry.val_start + 1]);
            out.push_str(&inner);
            out.push_str(&existing[servers_close..]);
            out
        }
    } else if let Some(last) = root_entries.last() {
        let indent = line_indent(existing, last.key_start);
        let add = format!(
            ",\n{indent}\"{servers_key}\": {{\n{indent}  \"{server_name}\": {entry_json}\n{indent}}}"
        );
        let mut out = String::with_capacity(existing.len() + add.len());
        out.push_str(&existing[..last.val_end]);
        out.push_str(&add);
        out.push_str(&existing[last.val_end..]);
        out
    } else {
        let _ = root_close;
        fresh.to_string()
    };

    serde_json::from_str::<Value>(&result).map_err(|err| unparsable(path, err))?;
    Ok(result)
}

/// Removes only the `"regia"` entry from `"mcpServers"` in `existing`, preserving all other
/// servers byte-for-byte in their original order. Returns `Ok(None)` when `"regia"` was absent.
///
/// # Errors
///
/// `connect_config_unparsable` when `existing` is not valid JSON.
pub fn remove_mcp_json(existing: &str, path: &Path) -> Result<Option<String>, SetupError> {
    remove_named_json(existing, path, "mcpServers", "regia")
}

/// Removes only `server_name` from the object `servers_key`. Returns `Ok(None)` when that server
/// is absent. Other keys stay byte-for-byte in their original order.
///
/// # Errors
///
/// `connect_config_unparsable` when `existing` is not a JSON object.
pub(crate) fn remove_named_json(
    existing: &str,
    path: &Path,
    servers_key: &str,
    server_name: &str,
) -> Result<Option<String>, SetupError> {
    let parsed: Value = serde_json::from_str(existing).map_err(|err| unparsable(path, err))?;
    let Some(root_obj) = parsed.as_object() else {
        return Err(unparsable(path, "root value must be a JSON object"));
    };
    if let Some(servers) = root_obj.get(servers_key)
        && !servers.is_object()
    {
        return Err(unparsable(path, format!("`{servers_key}` must be a JSON object")));
    }

    let bytes = existing.as_bytes();
    let root_open = skip_ws(bytes, 0);
    let (root_entries, _) =
        scan_object(bytes, root_open).ok_or_else(|| unparsable(path, "malformed root object"))?;
    let Some(servers_entry) = root_entries.iter().find(|e| e.key == servers_key) else {
        return Ok(None);
    };
    let (servers, servers_close) = scan_object(bytes, servers_entry.val_start)
        .ok_or_else(|| unparsable(path, format!("malformed {servers_key} object")))?;
    let Some(idx) = servers.iter().position(|e| e.key == server_name) else {
        return Ok(None);
    };

    let result = if servers.len() == 1 {
        // Only "regia" was inside mcpServers: leave `"mcpServers": {}`.
        let mut out = String::with_capacity(existing.len());
        out.push_str(&existing[..servers_entry.val_start + 1]);
        out.push_str(&existing[servers_close..]);
        out
    } else if idx > 0 {
        // Remove from end of previous entry through end of "regia" entry (consumes the comma).
        let prev_end = servers[idx - 1].val_end;
        let cur_end = servers[idx].val_end;
        let mut out = String::with_capacity(existing.len());
        out.push_str(&existing[..prev_end]);
        out.push_str(&existing[cur_end..]);
        out
    } else {
        // First entry with a sibling after it: remove from start of "regia" key through the
        // following comma + whitespace right up to the next entry's key_start.
        let cur_start = servers[idx].key_start;
        let next_start = servers[idx + 1].key_start;
        let mut out = String::with_capacity(existing.len());
        out.push_str(&existing[..cur_start]);
        out.push_str(&existing[next_start..]);
        out
    };

    serde_json::from_str::<Value>(&result).map_err(|err| unparsable(path, err))?;
    Ok(Some(result))
}

fn validate_client(client: &str) -> Result<(), SetupError> {
    if CLIENTS.contains(&client) {
        Ok(())
    } else {
        Err(SetupError::new(
            "connect_client_unknown",
            format!("`{client}` is not a known MCP client"),
            format!("use one of: {}", CLIENTS.join(", ")),
        ))
    }
}

/// Checks whether `<project>/.mcp.json` currently has a `"regia"` entry pointing at `regia_exe`
/// and `project`.
fn mcp_entry_matches(mcp_path: &Path, regia_exe: &Path, project: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(mcp_path) else {
        return false;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let Some(regia) = doc.get("mcpServers").and_then(|s| s.get("regia")) else {
        return false;
    };
    regia == &regia_mcp_entry(regia_exe, project)
}

fn agent_toml_matches(project: &Path, mode: &str) -> bool {
    let Some(expected) = mode_permissions(mode) else {
        return false;
    };
    let path = regia_core::brand::project_state_dir(project).join("agent.toml");
    if !path.is_file() {
        return false;
    }
    let cfg = regia_agent::AgentConfig::load(project);
    !cfg.read_only
        && expected.len() == cfg.permissions.len()
        && expected.iter().all(|p| cfg.permissions.contains(*p))
}

fn record_project_mode(state: &mut SetupState, project: &Path, mode: &str) {
    let key = project.display().to_string();
    let modes = state
        .extra
        .entry("project_modes".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(obj) = modes.as_object_mut() {
        obj.insert(key, json!(mode));
    }
}

/// Creates the project's assistant credential unless it has one.
fn write_credential(project: &Path) -> Result<(), SetupError> {
    let dir = regia_agent::endpoint::agent_dir(project);
    regia_agent::endpoint::prepare_dir(&dir)
        .and_then(|()| {
            if dir.join("assistant-token").is_file() {
                return Ok(());
            }
            regia_agent::endpoint::write_owner_only(
                &dir,
                "assistant-token",
                regia_agent::endpoint::new_token().as_bytes(),
            )
        })
        .map_err(|_| {
            SetupError::new(
                "setup_step_failed",
                "Cannot write the assistant credential",
                "check the project's .regia folder permissions",
            )
        })
}

/// Ends the project's assistant access: turns the seat off when `seat` asks for it, and removes
/// the assistant credential.
fn revoke_access(project: &Path, seat: Option<&str>) -> Result<(), SetupError> {
    if seat == Some("off") {
        regia_agent::seat::write(project, regia_agent::seat::Seat::Off).map_err(seat_error)?;
    }
    let credential = regia_agent::endpoint::agent_dir(project).join("assistant-token");
    if credential.is_file() {
        std::fs::remove_file(&credential).map_err(|err| {
            SetupError::new(
                "setup_step_failed",
                err.to_string(),
                "check credential file permissions",
            )
        })?;
    }
    Ok(())
}

/// Executes the core connect logic shared by `regia setup connect` and the `connect` step.
fn apply_connect(
    host: &dyn Host,
    project: &Path,
    client: &str,
    mode: &str,
    installed: &mut Vec<Installed>,
    opts: &ConnectOpts,
) -> Result<(String, Value), SetupError> {
    validate_client(client)?;
    super::client_config::check_legacy_flag(client, opts.scope, opts.vscode_legacy)?;
    if opts.scope == super::client_config::ClientScope::User
        && !super::client_config::is_documented_client(client)
    {
        return Err(SetupError::new(
            "connect_flag_mismatch",
            format!("`{client}` has no user-scope file writer"),
            "use `--scope project`, or `--client codex`, `gemini-cli`, or `vscode`",
        ));
    }
    if !matches!(mode, "local" | "copilot" | "orchestrate") {
        return Err(SetupError::new(
            "setup_answer_invalid",
            format!("`{mode}` is not a connected mode"),
            "use `--mode copilot` or `--mode orchestrate`",
        ));
    }
    if !project.is_dir() {
        return Err(SetupError::new(
            "setup_step_failed",
            format!("project folder does not exist: {}", project.display()),
            "create the project first (`regia new` or the `project` step)",
        ));
    }
    let abs_project = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let regia_exe = host.regia_exe();
    let entry = regia_mcp_entry(&regia_exe, &abs_project);
    let snippet = fresh_mcp_json(&regia_exe, &abs_project);
    let agent_path = regia_core::brand::project_state_dir(&abs_project).join("agent.toml");
    let agent_text = render_agent_toml(mode)?;
    let seat = regia_agent::seat::read(&abs_project).map_err(seat_error)?;
    if seat == regia_agent::seat::Seat::Off {
        return Err(SetupError::new(
            "seat_off",
            "The project's agent seat is off",
            "choose a seat with regia project seat assist before connecting",
        ));
    }
    let chosen = if mode == "orchestrate" {
        regia_agent::seat::Seat::Drive
    } else {
        regia_agent::seat::Seat::Assist
    };
    if mode == "local" {
        if !opts.dry_run {
            regia_agent::seat::write(&abs_project, chosen).map_err(seat_error)?;
        }
        return Ok((
            if opts.dry_run {
                "Would set the agent seat to assist (local mode)".into()
            } else {
                "Agent seat: assist (local mode)".into()
            },
            json!({"schema":SETUP_SCHEMA,"kind":"regia_setup_connect","mode":mode,"seat":"assist","project":abs_project}),
        ));
    }
    // Validate existing MCP data before changing any project setting.
    if client == "claude-code" && abs_project.join(".mcp.json").is_file() {
        let path = abs_project.join(".mcp.json");
        let text = std::fs::read_to_string(&path).map_err(|e| unparsable(&path, e))?;
        let _ = splice_mcp_json(&text, &path, &regia_exe, &abs_project)?;
    } else if super::client_config::is_documented_client(client) {
        render_documented(&DocumentedConnect {
            host,
            project: &abs_project,
            client,
            opts,
        })?;
    }
    if !opts.dry_run {
        write_credential(&abs_project)?;
        regia_agent::seat::write(&abs_project, chosen).map_err(seat_error)?;
    }

    match client {
        "claude-code" => {
            let mcp_path = abs_project.join(".mcp.json");
            let updated = if mcp_path.is_file() {
                let existing = std::fs::read_to_string(&mcp_path).map_err(|err| {
                    SetupError::new(
                        "setup_step_failed",
                        format!("cannot read {}: {err}", mcp_path.display()),
                        "check the file's permissions",
                    )
                })?;
                splice_mcp_json(&existing, &mcp_path, &regia_exe, &abs_project)?
            } else {
                snippet.clone()
            };
            let diff = commit_bytes(&mcp_path, updated.as_bytes(), opts.dry_run)?;
            commit_bytes(&agent_path, agent_text.as_bytes(), opts.dry_run)?;
            if !opts.dry_run {
                installed.push(Installed {
                    kind: "mcp_entry",
                    path: Some(mcp_path.clone()),
                    value: Some("regia".into()),
                });
                installed.push(Installed {
                    kind: "agent_profile",
                    path: Some(agent_path.clone()),
                    value: Some(mode.into()),
                });
            }
            let msg = if opts.dry_run {
                diff.unwrap_or_else(|| format!("{} is already current", mcp_path.display()))
            } else {
                format!(
                    "wrote {} and {} (mode: {mode})",
                    mcp_path.display(),
                    agent_path.display()
                )
            };
            let doc = json!({
                "schema": SETUP_SCHEMA,
                "kind": "regia_setup_connect",
                "action": "connect",
                "client": client,
                "mode": mode,
                "project": abs_project,
                "mcp_file": mcp_path,
                "agent_toml": agent_path,
                "mcp_entry": entry,
                "handoff": format!(
                    "Start a new assistant session in {} and approve the `regia` MCP server when asked.",
                    abs_project.display()
                ),
            });
            Ok((msg, doc))
        }
        "codex" | "gemini-cli" | "vscode" => {
            let ctx = DocumentedConnect {
                host,
                project: &abs_project,
                client,
                opts,
            };
            apply_documented(&ctx, mode, &agent_path, &agent_text, installed)
        }
        "generic-stdio" => {
            commit_bytes(&agent_path, agent_text.as_bytes(), opts.dry_run)?;
            if !opts.dry_run {
                installed.push(Installed {
                    kind: "agent_profile",
                    path: Some(agent_path.clone()),
                    value: Some(mode.into()),
                });
            }
            let cmd = format!(
                "{} mcp --project {}",
                super::steps::shell_path(&regia_exe),
                super::steps::shell_path(&abs_project)
            );
            let msg = format!(
                "printed generic-stdio MCP configuration for {}",
                abs_project.display()
            );
            let doc = json!({
                "schema": SETUP_SCHEMA,
                "kind": "regia_setup_connect",
                "action": "connect",
                "client": client,
                "mode": mode,
                "project": abs_project,
                "agent_toml": agent_path,
                "command": cmd,
                "mcp_json": snippet,
            });
            Ok((msg, doc))
        }
        "generic-http" => {
            commit_bytes(&agent_path, agent_text.as_bytes(), opts.dry_run)?;
            if !opts.dry_run {
                installed.push(Installed {
                    kind: "agent_profile",
                    path: Some(agent_path.clone()),
                    value: Some(mode.into()),
                });
            }
            let start_cmd = format!(
                "{} mcp --project {} --http",
                super::steps::shell_path(&regia_exe),
                super::steps::shell_path(&abs_project)
            );
            let token_cmd = format!("{} mcp token", super::steps::shell_path(&regia_exe));
            let msg = format!("printed generic-http MCP commands for {}", abs_project.display());
            let doc = json!({
                "schema": SETUP_SCHEMA,
                "kind": "regia_setup_connect",
                "action": "connect",
                "client": client,
                "mode": mode,
                "project": abs_project,
                "agent_toml": agent_path,
                "start_command": start_cmd,
                "token_command": token_cmd,
            });
            Ok((msg, doc))
        }
        _ => Err(SetupError::new(
            "connect_client_unknown",
            format!("`{client}` is not a known MCP client"),
            format!("use one of: {}", CLIENTS.join(", ")),
        )),
    }
}

/// The client, project and flags shared by a documented connect and its `--remove`.
#[derive(Copy, Clone)]
struct DocumentedConnect<'a> {
    host: &'a dyn Host,
    project: &'a Path,
    client: &'a str,
    opts: &'a ConnectOpts,
}

/// The client's file with the `regia` entry added, read and checked but not written.
fn render_documented(
    ctx: &DocumentedConnect<'_>,
) -> Result<super::client_config::RenderedConfig, SetupError> {
    let DocumentedConnect {
        host,
        project,
        client,
        opts,
    } = *ctx;
    let path = super::client_config::config_path(host, project, client, opts.scope, opts.vscode_legacy)?;
    let existing = if path.is_file() {
        Some(std::fs::read_to_string(&path).map_err(|err| io_failed(&path, err, false))?)
    } else {
        None
    };
    super::client_config::render(
        host,
        project,
        client,
        opts.scope,
        opts.vscode_legacy,
        existing.as_deref(),
    )
}

/// Writes a `.codex`, `.gemini` or VS Code file (ADR-16420) and the project's agent profile.
fn apply_documented(
    ctx: &DocumentedConnect<'_>,
    mode: &str,
    agent_path: &Path,
    agent_text: &str,
    installed: &mut Vec<Installed>,
) -> Result<(String, Value), SetupError> {
    let DocumentedConnect {
        project,
        client,
        opts,
        ..
    } = *ctx;
    let rendered = render_documented(ctx)?;
    let diff = commit_bytes(&rendered.path, rendered.text.as_bytes(), opts.dry_run)?;
    commit_bytes(agent_path, agent_text.as_bytes(), opts.dry_run)?;
    if !opts.dry_run {
        installed.push(Installed {
            kind: "mcp_entry",
            path: Some(rendered.path.clone()),
            value: Some("regia".into()),
        });
        installed.push(Installed {
            kind: "agent_profile",
            path: Some(agent_path.to_path_buf()),
            value: Some(mode.into()),
        });
    }
    let msg = if opts.dry_run {
        diff.clone()
            .unwrap_or_else(|| format!("{} is already current", rendered.path.display()))
    } else {
        format!(
            "wrote {} and {} (mode: {mode})",
            rendered.path.display(),
            agent_path.display()
        )
    };
    let scope = match opts.scope {
        super::client_config::ClientScope::Project => "project",
        super::client_config::ClientScope::User => "user",
    };
    let doc = json!({
        "schema": SETUP_SCHEMA,
        "kind": "regia_setup_connect",
        "action": if opts.dry_run { "dry_run" } else { "connect" },
        "client": client,
        "mode": mode,
        "scope": scope,
        "project": project,
        "mcp_file": rendered.path,
        "agent_toml": agent_path,
        "handoff": rendered.handoff,
        "cli_alternative": rendered.cli_alternative,
        "notes": rendered.notes,
        "diff": diff,
    });
    Ok((msg, doc))
}

/// Runs `regia setup connect` from the CLI (`SetupCommand::Connect`).
pub fn run_command(
    c: &ConnectArgs,
    host: &dyn Host,
    answers: &Answers,
    state: &mut SetupState,
    config: &Path,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    let project = c.project.clone().unwrap_or_else(|| project_dir(answers));
    let client = c
        .client
        .clone()
        .or_else(|| answers.client.clone())
        .unwrap_or_else(|| "claude-code".into());
    if let Err(err) = validate_client(&client) {
        super::report_error(out, c.json, &err);
        return EXIT_USAGE;
    }
    let scope = match super::client_config::parse_scope(&c.scope) {
        Ok(scope) => scope,
        Err(err) => {
            super::report_error(out, c.json, &err);
            return EXIT_USAGE;
        }
    };
    let opts = ConnectOpts {
        scope,
        dry_run: c.dry_run,
        vscode_legacy: c.vscode_legacy,
    };
    if let Err(err) = super::client_config::check_legacy_flag(&client, scope, c.vscode_legacy) {
        super::report_error(out, c.json, &err);
        return EXIT_USAGE;
    }
    if c.remove {
        if super::client_config::is_documented_client(&client) {
            let ctx = DocumentedConnect {
                host,
                project: &project,
                client: &client,
                opts: &opts,
            };
            return run_documented_remove(c, &ctx, state, config, out, terminal);
        }
        return run_remove(c, host, &project, state, config, out, terminal);
    }
    let mode = c.mode.clone().unwrap_or_else(|| {
        if matches!(answers.mode.as_str(), "copilot" | "orchestrate") {
            answers.mode.clone()
        } else {
            "copilot".into()
        }
    });
    if !matches!(mode.as_str(), "local" | "copilot" | "orchestrate") {
        let err = SetupError::new(
            "setup_answer_invalid",
            format!("`{mode}` is not a connected mode"),
            "use `--mode copilot` or `--mode orchestrate`",
        );
        super::report_error(out, c.json, &err);
        return EXIT_USAGE;
    }
    let writes_file = client == "claude-code" || super::client_config::is_documented_client(&client);
    if mode != "local" && writes_file && !c.dry_run && !c.yes && !terminal {
        let file = if super::client_config::is_documented_client(&client) {
            match super::client_config::config_path(host, &project, &client, scope, c.vscode_legacy) {
                Ok(path) => path,
                Err(err) => {
                    super::report_error(out, c.json, &err);
                    return EXIT_FAILED;
                }
            }
        } else {
            project.join(".mcp.json")
        };
        let err = SetupError::new(
            "setup_needs_user",
            format!(
                "writing {} needs the user's consent (write_outside)",
                file.display()
            ),
            "ask the user, then pass `--yes`",
        );
        super::report_error(out, c.json, &err);
        return EXIT_NEEDS_USER;
    }
    let mut installed = Vec::new();
    match apply_connect(host, &project, &client, &mode, &mut installed, &opts) {
        Ok((msg, doc)) => {
            if !c.dry_run {
                state.regia_path = Some(host.regia_exe());
                let abs = std::fs::canonicalize(&project).unwrap_or(project);
                record_project_mode(state, &abs, &mode);
                for item in &installed {
                    state.installed(item.kind, "connect", item.path.as_deref(), item.value.as_deref());
                }
                state.record("connect", "done", &abs.display().to_string(), None);
                if let Err(err) = state.save(config) {
                    super::report_error(out, c.json, &err);
                    return EXIT_FAILED;
                }
            }
            if c.json {
                super::write_line(out, &doc.to_string());
            } else {
                super::write_line(out, &msg);
                if let Some(snippet) = doc.get("mcp_json").and_then(Value::as_str) {
                    super::write_line(out, snippet.trim_end());
                }
                if let Some(cmd) = doc.get("command").and_then(Value::as_str) {
                    super::write_line(out, &format!("command: {cmd}"));
                }
                if let Some(cmd) = doc.get("start_command").and_then(Value::as_str) {
                    super::write_line(out, &format!("start: {cmd}"));
                }
                if let Some(cmd) = doc.get("token_command").and_then(Value::as_str) {
                    super::write_line(out, &format!("token: {cmd}"));
                }
                if let Some(alt) = doc.get("cli_alternative").and_then(Value::as_str)
                    && !alt.is_empty()
                {
                    super::write_line(out, &format!("or: {alt}"));
                }
                if let Some(notes) = doc.get("notes").and_then(Value::as_str)
                    && !notes.is_empty()
                {
                    super::write_line(out, notes);
                }
                if let Some(handoff) = doc.get("handoff").and_then(Value::as_str) {
                    super::write_line(out, handoff);
                }
            }
            EXIT_OK
        }
        Err(err) => {
            super::report_error(out, c.json, &err);
            EXIT_FAILED
        }
    }
}

/// `--remove` for the `.codex`, `.gemini` and VS Code files: delete only the `regia` entry, then reset the
/// project agent profile. A dry run prints the diff and leaves every file alone.
fn run_documented_remove(
    c: &ConnectArgs,
    ctx: &DocumentedConnect<'_>,
    state: &mut SetupState,
    config: &Path,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    let DocumentedConnect {
        host,
        project,
        client,
        opts,
    } = *ctx;
    let path = match super::client_config::config_path(host, project, client, opts.scope, opts.vscode_legacy)
    {
        Ok(path) => path,
        Err(err) => {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
    };
    if !c.dry_run && !c.yes && !terminal {
        let err = SetupError::new(
            "setup_needs_user",
            format!(
                "editing {} needs the user's consent (write_outside)",
                path.display()
            ),
            "ask the user, then pass `--yes`",
        );
        super::report_error(out, c.json, &err);
        return EXIT_NEEDS_USER;
    }
    let abs = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut diff = None;
    let mut removed = false;
    if path.is_file() {
        let existing = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                super::report_error(out, c.json, &io_failed(&path, err, false));
                return EXIT_FAILED;
            }
        };
        match super::client_config::render_removed(
            host,
            project,
            client,
            opts.scope,
            opts.vscode_legacy,
            &existing,
        ) {
            Ok((_, Some(updated))) => match commit_bytes(&path, updated.as_bytes(), c.dry_run) {
                Ok(printed) => {
                    diff = printed;
                    removed = !c.dry_run;
                }
                Err(err) => {
                    super::report_error(out, c.json, &err);
                    return EXIT_FAILED;
                }
            },
            Ok((_, None)) => {}
            Err(err) => {
                super::report_error(out, c.json, &err);
                return EXIT_FAILED;
            }
        }
    }
    let agent_path = regia_core::brand::project_state_dir(&abs).join("agent.toml");
    let mut reset_agent = false;
    if !c.dry_run && agent_path.is_file() {
        let default_toml = render_agent_toml("local").unwrap_or_default();
        if let Err(err) = commit_bytes(&agent_path, default_toml.as_bytes(), false) {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
        reset_agent = true;
    }
    if !c.dry_run {
        if let Err(err) = revoke_access(&abs, c.seat.as_deref()) {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
        state.regia_path = Some(host.regia_exe());
        record_project_mode(state, &abs, "local");
        state
            .installed
            .retain(|item| !(item.kind == "mcp_entry" && item.path.as_deref() == Some(path.as_path())));
        if let Err(err) = state.save(config) {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
    }
    let scope = match opts.scope {
        super::client_config::ClientScope::Project => "project",
        super::client_config::ClientScope::User => "user",
    };
    let doc = json!({
        "schema": SETUP_SCHEMA,
        "kind": "regia_setup_connect",
        "action": if c.dry_run { "dry_run" } else { "remove" },
        "client": client,
        "scope": scope,
        "mode": "local",
        "project": abs,
        "mcp_file": path,
        "removed_mcp": removed,
        "reset_agent_toml": reset_agent,
        "diff": diff,
    });
    if c.json {
        super::write_line(out, &doc.to_string());
    } else if c.dry_run {
        let text = doc.get("diff").and_then(Value::as_str).unwrap_or("no change");
        super::write_line(out, text);
    } else {
        super::write_line(out, &format!("disconnected {} (mode: local)", abs.display()));
    }
    EXIT_OK
}

fn run_remove(
    c: &ConnectArgs,
    host: &dyn Host,
    project: &Path,
    state: &mut SetupState,
    config: &Path,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    if !c.dry_run && !c.yes && !terminal {
        let err = SetupError::new(
            "setup_needs_user",
            format!(
                "editing {} needs the user's consent (write_outside)",
                project.join(".mcp.json").display()
            ),
            "ask the user, then pass `--yes`",
        );
        super::report_error(out, c.json, &err);
        return EXIT_NEEDS_USER;
    }
    let abs = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mcp_path = abs.join(".mcp.json");
    let mut removed_mcp = false;
    let mut diff = None;
    if mcp_path.is_file() {
        let existing = match std::fs::read_to_string(&mcp_path) {
            Ok(t) => t,
            Err(err) => {
                super::report_error(
                    out,
                    c.json,
                    &SetupError::new(
                        "setup_step_failed",
                        format!("cannot read {}: {err}", mcp_path.display()),
                        "check the file's permissions",
                    ),
                );
                return EXIT_FAILED;
            }
        };
        match remove_mcp_json(&existing, &mcp_path) {
            Ok(Some(updated)) => {
                match commit_bytes(&mcp_path, updated.as_bytes(), c.dry_run) {
                    Ok(printed) => diff = printed,
                    Err(err) => {
                        super::report_error(out, c.json, &err);
                        return EXIT_FAILED;
                    }
                }
                removed_mcp = !c.dry_run;
            }
            Ok(None) => {}
            Err(err) => {
                super::report_error(out, c.json, &err);
                return EXIT_FAILED;
            }
        }
    }
    let agent_path = regia_core::brand::project_state_dir(&abs).join("agent.toml");
    let mut reset_agent = false;
    if !c.dry_run && agent_path.is_file() {
        let default_toml = render_agent_toml("local").unwrap_or_default();
        if let Err(err) = commit_bytes(&agent_path, default_toml.as_bytes(), false) {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
        reset_agent = true;
    }
    if !c.dry_run {
        if let Err(err) = revoke_access(&abs, c.seat.as_deref()) {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
        state.regia_path = Some(host.regia_exe());
        record_project_mode(state, &abs, "local");
        state
            .installed
            .retain(|i| !(i.kind == "mcp_entry" && i.path.as_deref() == Some(mcp_path.as_path())));
        if let Err(err) = state.save(config) {
            super::report_error(out, c.json, &err);
            return EXIT_FAILED;
        }
    }
    let mut doc = json!({
        "schema": SETUP_SCHEMA,
        "kind": "regia_setup_connect",
        "action": if c.dry_run { "dry_run" } else { "remove" },
        "mode": "local",
        "project": abs,
        "removed_mcp": removed_mcp,
        "reset_agent_toml": reset_agent,
    });
    if c.dry_run {
        doc["diff"] = json!(diff);
    }
    if c.json {
        super::write_line(out, &doc.to_string());
    } else if c.dry_run {
        super::write_line(out, diff.as_deref().unwrap_or("no change"));
    } else {
        super::write_line(out, &format!("disconnected {} (mode: local)", abs.display()));
    }
    EXIT_OK
}

/// Check for the `connect` step in `STEPS`.
pub fn check_step(ctx: &Ctx) -> StepView {
    let c = Consent::WriteOutside;
    if ctx.answers.mode == "local" {
        return StepView::skipped(c, "Local-first mode (no editor connection)");
    }
    let client = ctx.answers.client.as_deref().unwrap_or("claude-code");
    let dir = project_dir(ctx.answers);
    let abs = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    match client {
        "claude-code" => {
            let mcp_path = abs.join(".mcp.json");
            if mcp_entry_matches(&mcp_path, &ctx.host.regia_exe(), &abs)
                && agent_toml_matches(&abs, &ctx.answers.mode)
            {
                return StepView::done(
                    c,
                    format!("Connected {} to {} ({})", abs.display(), client, ctx.answers.mode),
                );
            }
            let mut view = StepView::todo(
                c,
                format!(
                    "Write `regia` MCP entry to {} and {} profile to .regia/agent.toml",
                    mcp_path.display(),
                    ctx.answers.mode
                ),
            );
            view.why = Some("so your assistant can connect to the editor over MCP".into());
            view
        }
        "generic-stdio" | "generic-http" => {
            if ctx.state.done_with("connect", &abs.display().to_string())
                && agent_toml_matches(&abs, &ctx.answers.mode)
            {
                StepView::done(
                    c,
                    format!(
                        "Configured {} for {} ({})",
                        abs.display(),
                        client,
                        ctx.answers.mode
                    ),
                )
            } else {
                let mut view = StepView::todo(
                    c,
                    format!(
                        "Configure {} for {} ({} mode)",
                        abs.display(),
                        client,
                        ctx.answers.mode
                    ),
                );
                view.why = Some("so your assistant can connect to the editor over MCP".into());
                view
            }
        }
        "codex" | "gemini-cli" | "vscode" => {
            let scope = super::client_config::ClientScope::Project;
            let path = match super::client_config::config_path(ctx.host, &abs, client, scope, false) {
                Ok(path) => path,
                Err(err) => {
                    return StepView::todo(c, format!("Connect project to {client}"))
                        .problem(err.code, err.fix);
                }
            };
            let existing = std::fs::read_to_string(&path).ok();
            match super::client_config::render(ctx.host, &abs, client, scope, false, existing.as_deref()) {
                Ok(rendered)
                    if existing.as_deref() == Some(rendered.text.as_str())
                        && agent_toml_matches(&abs, &ctx.answers.mode) =>
                {
                    StepView::done(
                        c,
                        format!("Connected {} to {} ({})", abs.display(), client, ctx.answers.mode),
                    )
                }
                Ok(_) => {
                    let mut view = StepView::todo(
                        c,
                        format!(
                            "Write `regia` into {} and {} profile to .regia/agent.toml",
                            path.display(),
                            ctx.answers.mode
                        ),
                    );
                    view.why = Some("so your assistant can connect to the editor over MCP".into());
                    view
                }
                Err(err) => {
                    StepView::todo(c, format!("Connect project to {client}")).problem(err.code, err.fix)
                }
            }
        }
        other => StepView::todo(c, format!("Connect project to {other}")).problem(
            "connect_client_unknown",
            format!("set client to one of: {}", CLIENTS.join(", ")),
        ),
    }
}

/// Action for the `connect` step in `STEPS`.
pub fn run_step(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let client = ctx.answers.client.as_deref().unwrap_or("claude-code");
    let dir = project_dir(ctx.answers);
    let abs = std::fs::canonicalize(&dir).unwrap_or(dir);
    let _ = apply_connect(
        ctx.host,
        &abs,
        client,
        &ctx.answers.mode,
        installed,
        &ConnectOpts::project(),
    )?;
    Ok(abs.display().to_string())
}

fn seat_error(error: regia_agent::protocol::RpcError) -> SetupError {
    let code = match error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
    {
        Some("seat_invalid") => "seat_invalid",
        Some("seat_off") => "seat_off",
        _ => "seat_io",
    };
    SetupError::new(
        code,
        error.message,
        "check Regia.toml and choose drive, assist or off",
    )
}
