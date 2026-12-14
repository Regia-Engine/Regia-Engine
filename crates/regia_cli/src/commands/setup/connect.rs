// SPDX-License-Identifier: MPL-2.0
//! `regia setup connect` and the `connect` setup step (spec 125 §§ 5.3, 6.3, 6.6; ADR-13679).
//!
//! Writes the project's MCP client entry (byte-preserving merge on `<project>/.mcp.json` for
//! project-scope MCP files, keeping sibling servers byte-for-byte in order) and the mode's
//! permission profile in `<project>/.regia/agent.toml` (`copilot` or `orchestrate`), or prints the
//! snippet for `generic-stdio` / `generic-http`. `--remove` removes only the `"regia"` MCP entry
//! and resets `.regia/agent.toml` to the default profile.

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
    /// Working mode: `copilot` or `orchestrate`.
    #[arg(long)]
    pub mode: Option<String>,
    /// Disconnect: remove only the `regia` entry from `.mcp.json` and reset `.regia/agent.toml`.
    #[arg(long)]
    pub remove: bool,
    /// The user already agreed to writing the project's `.mcp.json` and `.regia/agent.toml`.
    #[arg(long)]
    pub yes: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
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
fn render_agent_toml(mode: &str) -> Result<String, SetupError> {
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
    let parsed: Value = serde_json::from_str(existing).map_err(|err| unparsable(path, err))?;
    let Some(root_obj) = parsed.as_object() else {
        return Err(unparsable(path, "root value must be a JSON object"));
    };
    if let Some(servers) = root_obj.get("mcpServers")
        && !servers.is_object()
    {
        return Err(unparsable(path, "`mcpServers` must be a JSON object"));
    }

    let entry_json =
        serde_json::to_string(&regia_mcp_entry(regia_exe, project)).unwrap_or_else(|_| "{}".into());
    let bytes = existing.as_bytes();
    let root_open = skip_ws(bytes, 0);
    let (root_entries, root_close) =
        scan_object(bytes, root_open).ok_or_else(|| unparsable(path, "malformed root object"))?;

    let result = if let Some(servers_entry) = root_entries.iter().find(|e| e.key == "mcpServers") {
        let (servers, servers_close) = scan_object(bytes, servers_entry.val_start)
            .ok_or_else(|| unparsable(path, "malformed mcpServers object"))?;
        if let Some(regia_entry) = servers.iter().find(|e| e.key == "regia") {
            let mut out = String::with_capacity(existing.len() + entry_json.len());
            out.push_str(&existing[..regia_entry.val_start]);
            out.push_str(&entry_json);
            out.push_str(&existing[regia_entry.val_end..]);
            out
        } else if let Some(last) = servers.last() {
            let indent = line_indent(existing, last.key_start);
            let sep = if existing[servers_entry.val_start..servers_close].contains('\n') {
                format!(",\n{indent}\"regia\": {entry_json}")
            } else {
                format!(", \"regia\": {entry_json}")
            };
            let mut out = String::with_capacity(existing.len() + sep.len());
            out.push_str(&existing[..last.val_end]);
            out.push_str(&sep);
            out.push_str(&existing[last.val_end..]);
            out
        } else {
            let indent = line_indent(existing, servers_entry.key_start);
            let inner = format!("\n{indent}  \"regia\": {entry_json}\n{indent}");
            let mut out = String::with_capacity(existing.len() + inner.len());
            out.push_str(&existing[..servers_entry.val_start + 1]);
            out.push_str(&inner);
            out.push_str(&existing[servers_close..]);
            out
        }
    } else if let Some(last) = root_entries.last() {
        let indent = line_indent(existing, last.key_start);
        let add = format!(",\n{indent}\"mcpServers\": {{\n{indent}  \"regia\": {entry_json}\n{indent}}}");
        let mut out = String::with_capacity(existing.len() + add.len());
        out.push_str(&existing[..last.val_end]);
        out.push_str(&add);
        out.push_str(&existing[last.val_end..]);
        out
    } else {
        let _ = root_close;
        fresh_mcp_json(regia_exe, project)
    };

    // Sanity check: the spliced JSON must still parse cleanly.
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
    let parsed: Value = serde_json::from_str(existing).map_err(|err| unparsable(path, err))?;
    let Some(root_obj) = parsed.as_object() else {
        return Err(unparsable(path, "root value must be a JSON object"));
    };
    if let Some(servers) = root_obj.get("mcpServers")
        && !servers.is_object()
    {
        return Err(unparsable(path, "`mcpServers` must be a JSON object"));
    }

    let bytes = existing.as_bytes();
    let root_open = skip_ws(bytes, 0);
    let (root_entries, _) =
        scan_object(bytes, root_open).ok_or_else(|| unparsable(path, "malformed root object"))?;
    let Some(servers_entry) = root_entries.iter().find(|e| e.key == "mcpServers") else {
        return Ok(None);
    };
    let (servers, servers_close) = scan_object(bytes, servers_entry.val_start)
        .ok_or_else(|| unparsable(path, "malformed mcpServers object"))?;
    let Some(idx) = servers.iter().position(|e| e.key == "regia") else {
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

/// Executes the core connect logic shared by `regia setup connect` and the `connect` step.
fn apply_connect(
    host: &dyn Host,
    project: &Path,
    client: &str,
    mode: &str,
    installed: &mut Vec<Installed>,
) -> Result<(String, Value), SetupError> {
    validate_client(client)?;
    if !matches!(mode, "copilot" | "orchestrate") {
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
            write_atomic(&mcp_path, updated.as_bytes()).map_err(|err| {
                SetupError::new(
                    "setup_step_failed",
                    format!("cannot write {}: {err}", mcp_path.display()),
                    "check that the project folder is writable",
                )
            })?;
            write_atomic(&agent_path, agent_text.as_bytes()).map_err(|err| {
                SetupError::new(
                    "setup_step_failed",
                    format!("cannot write {}: {err}", agent_path.display()),
                    "check that the project's .regia folder is writable",
                )
            })?;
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
            let msg = format!(
                "wrote {} and {} (mode: {mode})",
                mcp_path.display(),
                agent_path.display()
            );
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
        "generic-stdio" => {
            write_atomic(&agent_path, agent_text.as_bytes()).map_err(|err| {
                SetupError::new(
                    "setup_step_failed",
                    format!("cannot write {}: {err}", agent_path.display()),
                    "check that the project's .regia folder is writable",
                )
            })?;
            installed.push(Installed {
                kind: "agent_profile",
                path: Some(agent_path.clone()),
                value: Some(mode.into()),
            });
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
            write_atomic(&agent_path, agent_text.as_bytes()).map_err(|err| {
                SetupError::new(
                    "setup_step_failed",
                    format!("cannot write {}: {err}", agent_path.display()),
                    "check that the project's .regia folder is writable",
                )
            })?;
            installed.push(Installed {
                kind: "agent_profile",
                path: Some(agent_path.clone()),
                value: Some(mode.into()),
            });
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
    if c.remove {
        return run_remove(c, host, &project, state, config, out, terminal);
    }
    let client = c
        .client
        .clone()
        .or_else(|| answers.client.clone())
        .unwrap_or_else(|| "claude-code".into());
    if let Err(err) = validate_client(&client) {
        super::report_error(out, c.json, &err);
        return EXIT_USAGE;
    }
    let mode = c.mode.clone().unwrap_or_else(|| {
        if matches!(answers.mode.as_str(), "copilot" | "orchestrate") {
            answers.mode.clone()
        } else {
            "copilot".into()
        }
    });
    if !matches!(mode.as_str(), "copilot" | "orchestrate") {
        let err = SetupError::new(
            "setup_answer_invalid",
            format!("`{mode}` is not a connected mode"),
            "use `--mode copilot` or `--mode orchestrate`",
        );
        super::report_error(out, c.json, &err);
        return EXIT_USAGE;
    }
    if client == "claude-code" && !c.yes && !terminal {
        let err = SetupError::new(
            "setup_needs_user",
            format!(
                "writing {} needs the user's consent (write_outside)",
                project.join(".mcp.json").display()
            ),
            "ask the user, then pass `--yes`",
        );
        super::report_error(out, c.json, &err);
        return EXIT_NEEDS_USER;
    }
    let mut installed = Vec::new();
    match apply_connect(host, &project, &client, &mode, &mut installed) {
        Ok((msg, doc)) => {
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

fn run_remove(
    c: &ConnectArgs,
    host: &dyn Host,
    project: &Path,
    state: &mut SetupState,
    config: &Path,
    out: &mut dyn std::io::Write,
    terminal: bool,
) -> u8 {
    if !c.yes && !terminal {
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
                if let Err(err) = write_atomic(&mcp_path, updated.as_bytes()) {
                    super::report_error(
                        out,
                        c.json,
                        &SetupError::new(
                            "setup_step_failed",
                            format!("cannot write {}: {err}", mcp_path.display()),
                            "check the file's permissions",
                        ),
                    );
                    return EXIT_FAILED;
                }
                removed_mcp = true;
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
    if agent_path.is_file() {
        let default_toml = render_agent_toml("local").unwrap_or_default();
        if let Err(err) = write_atomic(&agent_path, default_toml.as_bytes()) {
            super::report_error(
                out,
                c.json,
                &SetupError::new(
                    "setup_step_failed",
                    format!("cannot write {}: {err}", agent_path.display()),
                    "check the file's permissions",
                ),
            );
            return EXIT_FAILED;
        }
        reset_agent = true;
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
    let doc = json!({
        "schema": SETUP_SCHEMA,
        "kind": "regia_setup_connect",
        "action": "remove",
        "mode": "local",
        "project": abs,
        "removed_mcp": removed_mcp,
        "reset_agent_toml": reset_agent,
    });
    if c.json {
        super::write_line(out, &doc.to_string());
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
    let _ = apply_connect(ctx.host, &abs, client, &ctx.answers.mode, installed)?;
    Ok(abs.display().to_string())
}
