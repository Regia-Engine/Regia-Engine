// SPDX-License-Identifier: MPL-2.0
//! Client configuration files for `regia setup connect` (spec 125 § 17, ADR-16420).
//!
//! The `.codex` TOML client, the `.gemini` settings client and VS Code / Copilot each have a documented project file, so the command
//! writes that file. The user file is written only when `--scope user` is set. Other keys, and
//! TOML comments, stay byte-for-byte. The command string is the bare name `regia` with args
//! `agent` and `--stdio`, which is the shape those clients document. Claude Code keeps its own
//! writer (absolute path, `mcp --project`).

use std::path::{Path, PathBuf};

use super::SetupError;
use super::answers::home;
use super::connect::{remove_named_json, splice_named_json};
use super::host::Host;

/// The server name every writer uses. The `.gemini` client's docs warn against underscores; this name has none.
pub const SERVER_NAME: &str = "regia";

/// JSON object for a client whose entry is `command` plus `args` (the `.gemini` settings file).
/// The command is the bare name `regia`; the args are `agent` and `--stdio`.
pub const GEMINI_ENTRY_JSON: &str = r#"{"command":"regia","args":["agent","--stdio"]}"#;

/// JSON object for a client that also requires `type` (VS Code / Copilot, both file shapes).
pub const VSCODE_ENTRY_JSON: &str = r#"{"type":"stdio","command":"regia","args":["agent","--stdio"]}"#;

/// `.codex` table appended when the file has no `regia` table. A trailing newline is part of the
/// span `--remove` deletes, so a fixture that already ended in a newline comes back unchanged.
const CODEX_TABLE: &str = "\
[mcp_servers.regia]\n\
command = \"regia\"\n\
args = [\"agent\", \"--stdio\"]\n";

/// Where `regia setup connect` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientScope {
    /// The project's file (the default).
    Project,
    /// The user file from the client's docs. Explicit only.
    User,
}

/// One planned write: the path and the full file text after the merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedConfig {
    /// File that would be written.
    pub path: PathBuf,
    /// UTF-8 contents after the merge.
    pub text: String,
    /// What to tell the user about starting a session.
    pub handoff: String,
    /// The client's own command line, when its docs give one.
    pub cli_alternative: String,
    /// Limits from the client's docs (trusted projects, an experimental setting, deprecation).
    pub notes: String,
}

/// Parses `--scope`.
///
/// # Errors
///
/// `connect_scope_invalid` when `text` is not `project` or `user`.
pub fn parse_scope(text: &str) -> Result<ClientScope, SetupError> {
    match text {
        "project" => Ok(ClientScope::Project),
        "user" => Ok(ClientScope::User),
        _ => Err(SetupError::new(
            "connect_scope_invalid",
            format!("`{text}` is not a connect scope"),
            "use `--scope project` (the default) or `--scope user`",
        )),
    }
}

/// Whether `client` is one of the writers added for the documented file shapes.
pub fn is_documented_client(client: &str) -> bool {
    matches!(client, "codex" | "gemini-cli" | "vscode")
}

/// Checks `--vscode-legacy` against the client and the scope.
///
/// # Errors
///
/// `connect_flag_mismatch` when the flag is set for another client, or with `--scope user`
/// (the older file is workspace-only).
pub fn check_legacy_flag(client: &str, scope: ClientScope, legacy: bool) -> Result<(), SetupError> {
    if !legacy {
        return Ok(());
    }
    if client != "vscode" {
        return Err(SetupError::new(
            "connect_flag_mismatch",
            "`--vscode-legacy` applies only to `--client vscode`",
            "drop the flag, or pass `--client vscode`",
        ));
    }
    if scope == ClientScope::User {
        return Err(SetupError::new(
            "connect_flag_mismatch",
            "the older VS Code file is a workspace file (`.vscode/mcp.json`) only",
            "use `--scope project` with `--vscode-legacy`, or drop the flag for the current file",
        ));
    }
    Ok(())
}

/// The file this client writes for `scope`, and the JSON servers key when the file is JSON.
fn destination(
    host: &dyn Host,
    project: &Path,
    client: &str,
    scope: ClientScope,
    legacy: bool,
) -> Result<(PathBuf, &'static str), SetupError> {
    let user_home = |what: &str| -> Result<PathBuf, SetupError> {
        home(host).ok_or_else(|| {
            SetupError::new(
                "connect_home_unset",
                format!("no home directory, so the {what} user file cannot be resolved"),
                "set USERPROFILE on Windows or HOME on other systems, or use `--scope project`",
            )
        })
    };
    match (client, scope, legacy) {
        ("codex", ClientScope::Project, _) => Ok((project.join(".codex").join("config.toml"), "")),
        ("codex", ClientScope::User, _) => Ok((user_home("Codex")?.join(".codex").join("config.toml"), "")),
        ("gemini-cli", ClientScope::Project, _) => {
            Ok((project.join(".gemini").join("settings.json"), "mcpServers"))
        }
        ("gemini-cli", ClientScope::User, _) => Ok((
            user_home("Gemini CLI")?.join(".gemini").join("settings.json"),
            "mcpServers",
        )),
        ("vscode", ClientScope::Project, false) => Ok((project.join(".mcp.json"), "mcpServers")),
        ("vscode", ClientScope::Project, true) => Ok((project.join(".vscode").join("mcp.json"), "servers")),
        ("vscode", ClientScope::User, false) => {
            let path = match host.env("COPILOT_HOME").filter(|v| !v.is_empty()) {
                Some(dir) => PathBuf::from(dir).join("mcp-config.json"),
                None => user_home("VS Code / Copilot")?
                    .join(".copilot")
                    .join("mcp-config.json"),
            };
            Ok((path, "mcpServers"))
        }
        _ => Err(SetupError::new(
            "connect_client_unknown",
            format!("`{client}` has no config writer"),
            "use codex, gemini-cli, vscode, claude-code, generic-stdio, or generic-http",
        )),
    }
}

fn notes_for(client: &str, legacy: bool) -> String {
    match client {
        "codex" => "Codex reads the project file only for a trusted project. The client resolves \
            `regia` on PATH; edit `command` to an absolute path if it should not."
            .into(),
        "gemini-cli" => "Gemini CLI warns against underscores in server names; this server is \
            named `regia`. The client resolves `regia` on PATH."
            .into(),
        "vscode" if legacy => "This is the older editor-managed VS Code file. It is deprecated; \
            its vendor announced removal for 2027-02. The current file is `.mcp.json` \
            (workspace) or the Copilot user `mcp-config.json`."
            .into(),
        "vscode" => "The workspace `.mcp.json` is read only when the setting \
            `chat.mcp.workspaceRootConfig.enabled` is on. The client resolves `regia` on PATH."
            .into(),
        _ => String::new(),
    }
}

fn cli_alternative(client: &str) -> String {
    match client {
        "codex" => "codex mcp add regia -- regia agent --stdio".into(),
        "gemini-cli" => "gemini mcp add regia regia agent --stdio".into(),
        _ => String::new(),
    }
}

fn handoff(project: &Path, client: &str) -> String {
    format!(
        "I wrote the editor connection for {client} into the project. Start a new session of your \
         assistant in {} and approve the `regia` server when it asks.",
        project.display()
    )
}

fn fresh_json(servers_key: &str, entry_json: &str) -> String {
    format!("{{\n  \"{servers_key}\": {{\n    \"{SERVER_NAME}\": {entry_json}\n  }}\n}}\n")
}

/// The file `render` would write, without reading it.
///
/// # Errors
///
/// `connect_home_unset` when a user path needs a home directory and none is set.
/// `connect_client_unknown` when `client` is not a documented writer.
pub fn config_path(
    host: &dyn Host,
    project: &Path,
    client: &str,
    scope: ClientScope,
    legacy: bool,
) -> Result<PathBuf, SetupError> {
    destination(host, project, client, scope, legacy).map(|(path, _)| path)
}

/// Merges the `regia` server into `existing` (empty when the file is new).
///
/// # Errors
///
/// `connect_config_unparsable` when an existing file is not valid JSON or TOML.
/// `connect_home_unset` when a user path needs a home directory and none is set.
/// `connect_client_unknown` when `client` is not a documented writer.
pub fn render(
    host: &dyn Host,
    project: &Path,
    client: &str,
    scope: ClientScope,
    legacy: bool,
    existing: Option<&str>,
) -> Result<RenderedConfig, SetupError> {
    let (path, servers_key) = destination(host, project, client, scope, legacy)?;
    let text = match client {
        "codex" => merge_codex_toml(existing.unwrap_or(""), &path)?,
        "gemini-cli" => merge_json(existing.unwrap_or(""), &path, servers_key, GEMINI_ENTRY_JSON)?,
        "vscode" => merge_json(existing.unwrap_or(""), &path, servers_key, VSCODE_ENTRY_JSON)?,
        _ => {
            return Err(SetupError::new(
                "connect_client_unknown",
                format!("`{client}` has no config writer"),
                "use codex, gemini-cli, or vscode",
            ));
        }
    };
    Ok(RenderedConfig {
        path,
        text,
        handoff: handoff(project, client),
        cli_alternative: cli_alternative(client),
        notes: notes_for(client, legacy),
    })
}

/// File text after deleting only the `regia` entry. `Ok(None)` when the file has no such entry
/// (the caller leaves the file alone).
///
/// # Errors
///
/// `connect_config_unparsable` when `existing` is not valid for the client's format.
pub fn render_removed(
    host: &dyn Host,
    project: &Path,
    client: &str,
    scope: ClientScope,
    legacy: bool,
    existing: &str,
) -> Result<(PathBuf, Option<String>), SetupError> {
    let (path, servers_key) = destination(host, project, client, scope, legacy)?;
    let updated = match client {
        "codex" => remove_codex_toml(existing, &path)?,
        "gemini-cli" | "vscode" => remove_named_json(existing, &path, servers_key, SERVER_NAME)?,
        _ => {
            return Err(SetupError::new(
                "connect_client_unknown",
                format!("`{client}` has no config writer"),
                "use codex, gemini-cli, or vscode",
            ));
        }
    };
    Ok((path, updated))
}

fn merge_json(
    existing: &str,
    path: &Path,
    servers_key: &str,
    entry_json: &str,
) -> Result<String, SetupError> {
    if existing.is_empty() {
        return Ok(fresh_json(servers_key, entry_json));
    }
    let fresh = fresh_json(servers_key, entry_json);
    splice_named_json(existing, path, servers_key, SERVER_NAME, entry_json, &fresh)
}

fn toml_error(path: &Path, detail: impl std::fmt::Display) -> SetupError {
    SetupError::new(
        "connect_config_unparsable",
        format!("{} is not valid TOML: {detail}", path.display()),
        "fix the TOML syntax (nothing was written), then run connect again",
    )
}

fn parse_toml(text: &str, path: &Path) -> Result<(), SetupError> {
    if text.is_empty() {
        return Ok(());
    }
    toml::from_str::<toml::Value>(text).map_err(|err| toml_error(path, err))?;
    Ok(())
}

/// A line that opens the `.codex` `regia` table, or a dotted key of that table.
fn is_regia_line(line: &str) -> bool {
    let trimmed = line.trim().trim_end_matches('\r');
    let head = trimmed.split('#').next().unwrap_or(trimmed).trim();
    head == "[mcp_servers.regia]"
        || head.starts_with("[mcp_servers.regia.")
        || head.starts_with("mcp_servers.regia.")
        || head.starts_with("mcp_servers.regia ")
}

fn is_table_header(line: &str) -> bool {
    line.trim_start().trim_end_matches('\r').starts_with('[')
}

/// Byte ranges of Regia's tables and dotted keys, as half-open indexes into `text`.
fn regia_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    while offset < text.len() {
        let rel = text[offset..].find('\n').map_or(text.len() - offset, |n| n + 1);
        let end = offset + rel;
        lines.push((offset, end, &text[offset..end]));
        offset = end;
    }
    let mut i = 0;
    while i < lines.len() {
        let (start, end, line) = lines[i];
        if is_regia_line(line) && is_table_header(line) {
            let mut stop = end;
            let mut j = i + 1;
            while j < lines.len() && !is_table_header(lines[j].2) {
                stop = lines[j].1;
                j += 1;
            }
            spans.push((start, stop));
            i = j;
            continue;
        }
        if is_regia_line(line) {
            spans.push((start, end));
        }
        i += 1;
    }
    spans
}

fn merge_codex_toml(existing: &str, path: &Path) -> Result<String, SetupError> {
    parse_toml(existing, path)?;
    let spans = regia_spans(existing);
    let text = if spans.is_empty() {
        let mut out = existing.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(CODEX_TABLE);
        out
    } else {
        replace_spans(existing, &spans, CODEX_TABLE)
    };
    parse_toml(&text, path)?;
    Ok(text)
}

fn remove_codex_toml(existing: &str, path: &Path) -> Result<Option<String>, SetupError> {
    parse_toml(existing, path)?;
    let spans = regia_spans(existing);
    if spans.is_empty() {
        return Ok(None);
    }
    let text = replace_spans(existing, &spans, "");
    parse_toml(&text, path)?;
    Ok(Some(text))
}

/// Replaces each span with `insert` (only the first span receives it; later spans are deleted).
fn replace_spans(text: &str, spans: &[(usize, usize)], insert: &str) -> String {
    let mut out = String::with_capacity(text.len() + insert.len());
    let mut cursor = 0usize;
    for (n, (start, end)) in spans.iter().copied().enumerate() {
        out.push_str(&text[cursor..start]);
        if n == 0 {
            out.push_str(insert);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// A line diff of `before` and `after`. Common leading and trailing lines are omitted.
pub fn unified_diff(path: &Path, before: &str, after: &str) -> String {
    let old = split_lines(before);
    let new = split_lines(after);
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let mut out = format!("--- {}\n+++ {}\n", path.display(), path.display());
    for line in &old[prefix..old.len() - suffix] {
        out.push('-');
        push_line(&mut out, line);
    }
    for line in &new[prefix..new.len() - suffix] {
        out.push('+');
        push_line(&mut out, line);
    }
    out
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut offset = 0usize;
    while offset < text.len() {
        let rel = text[offset..].find('\n').map_or(text.len() - offset, |n| n + 1);
        lines.push(&text[offset..offset + rel]);
        offset += rel;
    }
    lines
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    if !line.ends_with('\n') {
        out.push('\n');
    }
}

/// `<file>.bak` beside `path` (`config.toml` becomes `config.toml.bak`).
pub fn backup_path(path: &Path) -> PathBuf {
    match path.file_name().and_then(|s| s.to_str()) {
        Some(name) => path.with_file_name(format!("{name}.bak")),
        None => path.with_extension("bak"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_append_keeps_comments_and_remove_restores_the_fixture() {
        let original = "# zeta stays\n[mcp_servers.zeta]\ncommand = \"zeta\" # keep\n\n\
            [mcp_servers.alpha]\ncommand = \"alpha\"\n";
        let path = Path::new("config.toml");
        let merged = merge_codex_toml(original, path).expect("merge");
        assert!(merged.starts_with(original), "{merged}");
        assert!(merged.contains("[mcp_servers.regia]\n"));
        assert!(merged.contains("args = [\"agent\", \"--stdio\"]\n"));
        assert!(merged.contains("# zeta stays"));
        assert!(merged.contains("command = \"zeta\" # keep"));
        let removed = remove_codex_toml(&merged, path)
            .expect("remove")
            .expect("changed");
        assert_eq!(removed, original);
    }

    #[test]
    fn codex_rejects_invalid_toml_without_rewriting() {
        let err = merge_codex_toml("[\n", Path::new("config.toml")).expect_err("bad");
        assert_eq!(err.code, "connect_config_unparsable");
    }

    #[test]
    fn json_merge_keeps_unrelated_keys() {
        let original = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"zeta\": {\"command\": \"z\"},\n    \"alpha\": {\"command\": \"a\"}\n  }\n}\n";
        let path = Path::new("settings.json");
        let merged = merge_json(original, path, "mcpServers", GEMINI_ENTRY_JSON).expect("merge");
        assert!(merged.contains("\"theme\": \"dark\""), "{merged}");
        assert!(merged.contains("\"zeta\": {\"command\": \"z\"}"), "{merged}");
        assert!(merged.contains("\"alpha\": {\"command\": \"a\"}"), "{merged}");
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("json");
        assert_eq!(parsed["mcpServers"]["regia"]["command"], "regia");
        assert_eq!(parsed["mcpServers"]["regia"]["args"][0], "agent");
        let removed = remove_named_json(&merged, path, "mcpServers", SERVER_NAME)
            .expect("remove")
            .expect("changed");
        assert_eq!(removed, original);
    }
}
