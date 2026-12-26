// SPDX-License-Identifier: MPL-2.0
//! Out-of-process add-on manager and start-on-open allowlist (`specs/57` § 6, `specs/19` § 9,
//! ADR-15350).
//!
//! Covers two surfaces:
//! - **Add-on manager (R2):** combines project/engine extensions from [`ExtensionRegistry`] with
//!   user-installed add-on packages under `<user dir>/extensions/`, reporting version, publisher,
//!   local Regia version-range compatibility, enable/disable state, and an offline local Update
//!   path (no marketplace, no network).
//! - **Start on project open (R6):** reads and edits `[extensions] start_on_open` in `Regia.toml`.
//!   Only installed add-ons (user-level tools or installed user packages) may start on project
//!   open; manifests stored inside `<project>/.regia/tools/` are always refused, and safe mode
//!   skips every entry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::manifest::{ExtensionManifest, valid_id as valid_extension_id};
use regia_framework::extension::project::{self, ExtensionsConfig};
use semver::{Version, VersionReq};
use serde_json::{Value, json};

use crate::tools::host::ToolHost;
use crate::tools::manifest::{MANIFEST_SUFFIX, ManifestSource, valid_id as valid_tool_id};
use crate::viewport_agent::Handler;

const GUIDE_HINT: &str = "see book/agents/addon-manager.md";

/// A pluggable local add-on updater hook `(id, source_path, user_extensions_dir)`.
pub type AddonUpdater =
    Arc<dyn Fn(&str, &Path, &Path) -> Result<AddonUpdateOutcome, AddonError> + Send + Sync>;

/// Optional configuration for the add-on manager (used by tests and packaging integrations).
#[derive(Resource, Default, Clone)]
pub struct AddonManagerConfig {
    /// Overrides `<user dir>/extensions/` when set.
    pub user_extensions_dir: Option<PathBuf>,
    /// Overrides the running editor version used for local range checks when set.
    pub engine_version: Option<Version>,
    /// Optional updater hook that replaces the default local-directory update path.
    pub updater: Option<AddonUpdater>,
}

/// Where an add-on or extension entry was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddonSource {
    /// Installed in the user extensions directory (`<user dir>/extensions/<id>`).
    Installed,
    /// Found under the open project (`<project>/extensions/` or `extension_paths`).
    Project,
    /// Bundled with the engine (`<engine>/extensions/`).
    Engine,
}

impl AddonSource {
    /// Wire name of this source.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Project => "project",
            Self::Engine => "engine",
        }
    }
}

/// Local Regia version-range check status (R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionCheckStatus {
    /// The manifest declares a Regia version range and this editor satisfies it.
    Compatible,
    /// This editor is outside the manifest's declared Regia version range.
    Incompatible,
    /// The manifest declares no Regia version range.
    Unchecked,
}

impl VersionCheckStatus {
    /// Wire name of this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compatible => "compatible",
            Self::Incompatible => "incompatible",
            Self::Unchecked => "unchecked",
        }
    }
}

/// Result of checking a manifest's declared Regia version range against the running editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionCheck {
    /// Compatibility classification.
    pub status: VersionCheckStatus,
    /// Human-readable reason when incompatible.
    pub reason: Option<String>,
    /// Minimum engine version declared in `[engine]`, when present.
    pub min_version: Option<String>,
    /// Maximum engine version declared in `[engine]`, when present.
    pub max_version: Option<String>,
}

impl VersionCheck {
    /// Serializes this version-check state to protocol JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status.as_str(),
            "reason": self.reason,
            "min_version": self.min_version,
            "max_version": self.max_version,
        })
    }
}

/// One add-on or extension entry displayed by the Extensions panel and returned by
/// `editor.addon_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAddon {
    /// Extension or add-on id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Semver version string.
    pub version: String,
    /// Publisher name (may be empty).
    pub publisher: String,
    /// License text (may be empty).
    pub licence: String,
    /// Short description (may be empty).
    pub description: String,
    /// Where the package was discovered.
    pub source: AddonSource,
    /// Current state (`active`, `enabled`, `disabled`, `available`, `failed`, `filtered`,
    /// `incompatible`).
    pub state: String,
    /// Whether the add-on is enabled for the open project.
    pub enabled: bool,
    /// Local version-range check against the running editor.
    pub version_check: VersionCheck,
    /// Whether `Regia.toml [extensions] start_on_open` lists this add-on.
    pub start_on_open: bool,
    /// Editor tool ids declared by `[[editor_tool]]` entries in `regia-plugin.toml`.
    pub editor_tools: Vec<String>,
    /// Package directory on disk.
    pub path: PathBuf,
    /// Whether [`ExtensionRegistry`] currently tracks this id.
    pub in_registry: bool,
    /// BLAKE3 hex hash of `regia-plugin.toml`.
    pub manifest_hash: String,
}

impl ManagedAddon {
    /// Serializes this add-on entry to protocol JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "version": self.version,
            "publisher": self.publisher,
            "licence": self.licence,
            "description": self.description,
            "source": self.source.as_str(),
            "state": self.state,
            "enabled": self.enabled,
            "version_check": self.version_check.to_json(),
            "start_on_open": self.start_on_open,
            "editor_tools": self.editor_tools,
            "path": self.path.display().to_string(),
            "in_registry": self.in_registry,
            "manifest_hash": self.manifest_hash,
        })
    }
}

/// Outcome of a local add-on update (`editor.addon_update` / Extensions panel Update button).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonUpdateOutcome {
    /// Updated add-on id.
    pub id: String,
    /// Previous installed version.
    pub old_version: String,
    /// New installed version.
    pub new_version: String,
    /// New publisher text.
    pub publisher: String,
    /// Version-check state of the new package.
    pub version_check: VersionCheck,
    /// Non-fatal warnings (such as `publisher_changed` or `hash_changed`).
    pub warnings: Vec<String>,
    /// Installed package directory on disk.
    pub path: PathBuf,
}

impl AddonUpdateOutcome {
    /// Serializes this update outcome to protocol JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "old_version": self.old_version,
            "new_version": self.new_version,
            "publisher": self.publisher,
            "version_check": self.version_check.to_json(),
            "warnings": self.warnings,
            "path": self.path.display().to_string(),
        })
    }
}

/// Error returned by add-on manager operations, carrying a stable lowercase protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonError {
    /// Lowercase ASCII protocol error code.
    pub code: &'static str,
    /// Human-readable explanation.
    pub message: String,
}

impl AddonError {
    /// Creates an error with a stable protocol code and explanation.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Converts this error to a JSON-RPC [`RpcError`].
    #[must_use]
    pub fn into_rpc(self, id: &str) -> RpcError {
        let rpc_code = match self.code {
            "addon_not_installed" | "addon_source_not_found" => protocol::NOT_FOUND,
            "addon_network_disabled" | "addon_update_unsupported" | "addon_project_required" => {
                protocol::UNSUPPORTED
            }
            "io_failed" => protocol::INTERNAL_ERROR,
            _ => protocol::INVALID_PARAMS,
        };
        RpcError {
            code: rpc_code,
            message: format!("{}: {}", self.code, self.message),
            data: Some(json!({
                "code": self.code,
                "id": id,
                "detail": self.message,
                "hint": GUIDE_HINT,
            })),
        }
    }
}

/// One skipped entry from `[extensions] start_on_open` with why it did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOnOpenSkip {
    /// Configured id from `Regia.toml`.
    pub id: String,
    /// Stable lowercase reason code.
    pub reason: &'static str,
}

/// Resolved start-on-open plan for a project (R6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartOnOpenPlan {
    /// Raw ids listed in `Regia.toml [extensions] start_on_open`.
    pub configured: Vec<String>,
    /// Installed tool ids eligible to launch on project open.
    pub eligible: Vec<String>,
    /// Entries skipped with their reason codes.
    pub skipped: Vec<StartOnOpenSkip>,
    /// Whether safe mode is active (when true, `eligible` is always empty).
    pub safe_mode: bool,
}

impl StartOnOpenPlan {
    /// Serializes this plan to protocol JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "configured": self.configured,
            "eligible": self.eligible,
            "skipped": self.skipped.iter().map(|s| json!({
                "id": s.id,
                "reason": s.reason,
            })).collect::<Vec<_>>(),
            "safe_mode": self.safe_mode,
        })
    }
}

/// The running editor's semver version (overridable via [`AddonManagerConfig::engine_version`]).
#[must_use]
pub fn editor_version(world: &World) -> Version {
    if let Some(version) = world
        .get_resource::<AddonManagerConfig>()
        .and_then(|cfg| cfg.engine_version.clone())
    {
        return version;
    }
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| Version::new(0, 9, 0))
}

/// The user extensions directory (`<user dir>/extensions/`), or the override from
/// [`AddonManagerConfig::user_extensions_dir`].
#[must_use]
pub fn user_extensions_dir(world: &World) -> Option<PathBuf> {
    if let Some(dir) = world
        .get_resource::<AddonManagerConfig>()
        .and_then(|cfg| cfg.user_extensions_dir.clone())
    {
        return Some(dir);
    }
    regia_platform::paths::user_dir().map(|dir| dir.join("extensions"))
}

/// Checks an extension's `[engine]` version range (and optional `[requires] regia` requirement)
/// against `engine`. Purely local and deterministic (no network).
#[must_use]
pub fn check_engine_range(
    engine: &Version,
    min: Option<&Version>,
    max: Option<&Version>,
    requires_regia: Option<&str>,
) -> VersionCheck {
    let min_version = min.map(ToString::to_string);
    let max_version = max.map(ToString::to_string);
    if let Some(min_v) = min
        && engine < min_v
    {
        return VersionCheck {
            status: VersionCheckStatus::Incompatible,
            reason: Some(format!("engine {engine} is below min_version {min_v}")),
            min_version,
            max_version,
        };
    }
    if let Some(max_v) = max
        && engine > max_v
    {
        return VersionCheck {
            status: VersionCheckStatus::Incompatible,
            reason: Some(format!("engine {engine} is above max_version {max_v}")),
            min_version,
            max_version,
        };
    }
    if let Some(req_text) = requires_regia.filter(|s| !s.trim().is_empty()) {
        match VersionReq::parse(req_text) {
            Ok(req) if !req.matches(engine) => {
                return VersionCheck {
                    status: VersionCheckStatus::Incompatible,
                    reason: Some(format!(
                        "engine {engine} does not satisfy requires.regia `{req_text}`"
                    )),
                    min_version,
                    max_version,
                };
            }
            Err(err) => {
                return VersionCheck {
                    status: VersionCheckStatus::Incompatible,
                    reason: Some(format!("invalid requires.regia `{req_text}`: {err}")),
                    min_version,
                    max_version,
                };
            }
            Ok(_) => {
                return VersionCheck {
                    status: VersionCheckStatus::Compatible,
                    reason: None,
                    min_version,
                    max_version,
                };
            }
        }
    }
    let status = if min.is_some() || max.is_some() {
        VersionCheckStatus::Compatible
    } else {
        VersionCheckStatus::Unchecked
    };
    VersionCheck {
        status,
        reason: None,
        min_version,
        max_version,
    }
}

/// Whether `source` looks like a network URL (which the offline add-on manager always refuses).
#[must_use]
pub fn is_network_source(source: &str) -> bool {
    let lower = source.trim().to_ascii_lowercase();
    [
        "http://", "https://", "ftp://", "ftps://", "ssh://", "git://", "s3://",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Reads any `[[editor_tool]] manifest = "..."` entries from a `regia-plugin.toml` text and
/// extracts their tool ids (derived from `<id>.tool.toml` or parsed from the manifest file when
/// present inside `package_dir`).
#[must_use]
pub fn parse_package_editor_tools(package_dir: &Path, plugin_toml: &str) -> Vec<String> {
    let Ok(table) = plugin_toml.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Some(entries) = table.get("editor_tool").and_then(toml::Value::as_array) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries {
        let Some(rel) = entry.get("manifest").and_then(toml::Value::as_str) else {
            continue;
        };
        if regia_core::project_path::check_relative(rel).is_err() {
            continue;
        }
        let path = package_dir.join(rel);
        let file_id = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|name| name.strip_suffix(MANIFEST_SUFFIX))
            .filter(|id| valid_tool_id(id))
            .map(str::to_owned);
        if let Some(id) = file_id
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// Reads the optional `[requires] regia = "..."` string from a tool manifest file when present.
fn read_tool_requires_regia(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let table = text.parse::<toml::Table>().ok()?;
    table.get("requires")?.get("regia")?.as_str().map(str::to_owned)
}

/// Reads `[extensions] start_on_open` and `[extensions] disabled` (for the host platform) from
/// `<project>/Regia.toml`. Missing file or missing keys return empty lists.
///
/// # Errors
///
/// Returns an error if `Regia.toml` cannot be read or is not valid TOML, or if `start_on_open`
/// is not an array of strings.
pub fn read_project_start_on_open(project: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let path = project.join("Regia.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    parse_start_on_open(&text)
}

/// Parses `[extensions] start_on_open` and the effective `disabled` list from `Regia.toml` text.
///
/// # Errors
///
/// Returns an error if `text` is not valid TOML or `start_on_open` is not an array of strings.
pub fn parse_start_on_open(text: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_owned())?;
    let config = ExtensionsConfig::from_project_toml(text).map_err(|e| e.0)?;
    let (_, disabled) = config.effective_lists(host_platform_name());
    let Some(ext) = table.get("extensions").and_then(toml::Value::as_table) else {
        return Ok((Vec::new(), disabled));
    };
    let Some(value) = ext.get("start_on_open") else {
        return Ok((Vec::new(), disabled));
    };
    let array = value
        .as_array()
        .ok_or_else(|| "[extensions].start_on_open must be an array of strings".to_owned())?;
    let mut ids = Vec::with_capacity(array.len());
    for item in array {
        let id = item
            .as_str()
            .ok_or_else(|| "[extensions].start_on_open entries must be strings".to_owned())?;
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_owned());
        }
    }
    Ok((ids, disabled))
}

/// Updates `[extensions] start_on_open = [...]` in `Regia.toml` text in place, keeping comments
/// and every other key untouched.
///
/// # Errors
///
/// Returns an error if `text` is invalid TOML, any id fails [`valid_tool_id`], or the resulting
/// text does not parse back to `ids`.
pub fn set_start_on_open_text(text: &str, ids: &[String]) -> Result<String, String> {
    let mut deduped = Vec::with_capacity(ids.len());
    for id in ids {
        if !valid_tool_id(id) {
            return Err(format!(
                "invalid add-on id {id:?}: must be 1-64 bytes of a-z, 0-9, `_` and `-`"
            ));
        }
        if !deduped.contains(id) {
            deduped.push(id.clone());
        }
    }
    // Validate existing TOML before editing.
    let _: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_owned())?;
    let formatted = format_toml_string_list(&deduped);
    let edited = set_toml_table_key(text, "extensions", "start_on_open", &formatted);
    let (round_tripped, _) = parse_start_on_open(&edited)?;
    if round_tripped != deduped {
        return Err("could not update [extensions].start_on_open in place; edit Regia.toml by hand".into());
    }
    Ok(edited)
}

/// Writes `[extensions] start_on_open` into `<project>/Regia.toml` atomically.
///
/// # Errors
///
/// Returns an [`AddonError`] on invalid ids or file I/O failure.
pub fn write_project_start_on_open(project: &Path, ids: &[String]) -> Result<(), AddonError> {
    let path = project.join("Regia.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(AddonError::new("io_failed", format!("{}: {err}", path.display()))),
    };
    let edited =
        set_start_on_open_text(&text, ids).map_err(|msg| AddonError::new("manifest_invalid", msg))?;
    write_atomic(&path, edited.as_bytes())
}

fn format_toml_string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| toml::Value::String(s.clone()).to_string())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn toml_header_of(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with("[[") {
        return Some("");
    }
    let inner = trimmed.strip_prefix('[')?;
    let end = inner.find(']')?;
    Some(inner[..end].trim())
}

fn toml_key_of(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let eq = trimmed.find('=')?;
    let key = trimmed[..eq].trim();
    (!key.is_empty() && !key.starts_with('#')).then_some(key)
}

fn toml_value_span(lines: &[&str], start: usize) -> usize {
    let mut depth: i32 = 0;
    let mut in_str: Option<char> = None;
    for (n, line) in lines.iter().enumerate().skip(start) {
        let text = if n == start {
            line.split_once('=').map_or("", |(_, v)| v)
        } else {
            line
        };
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match (in_str, c) {
                (Some(_), '\\') => {
                    chars.next();
                }
                (Some(q), c) if c == q => in_str = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => in_str = Some(c),
                (None, '#') => break,
                (None, '[' | '{') => depth += 1,
                (None, ']' | '}') => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 && in_str.is_none() {
            return n - start + 1;
        }
    }
    lines.len() - start
}

fn set_toml_table_key(text: &str, table: &str, key: &str, value: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut current = String::new();
    let mut table_header: Option<usize> = None;
    let mut table_end: Option<usize> = None;
    let mut found: Option<(usize, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some(h) = toml_header_of(line) {
            if table_header.is_some() && table_end.is_none() {
                table_end = Some(i);
            }
            current = h.to_owned();
            if current == table {
                table_header = Some(i);
                table_end = None;
            }
            continue;
        }
        if current == table && found.is_none() && toml_key_of(line) == Some(key) {
            found = Some((i, toml_value_span(&lines, i)));
        }
    }
    let new_line = format!("{key} = {value}");
    let mut out: Vec<String> = lines.iter().map(|s| (*s).to_owned()).collect();
    if let Some((at, span)) = found {
        out.splice(at..at + span, [new_line]);
    } else if let Some(h) = table_header {
        let end = table_end.unwrap_or(out.len());
        let mut at = end;
        while at > h + 1 && out[at - 1].trim().is_empty() {
            at -= 1;
        }
        out.insert(at, new_line);
    } else {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.push(format!("[{table}]"));
        out.push(new_line);
    }
    let mut joined = out.join("\n");
    joined.push('\n');
    joined
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), AddonError> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            AddonError::new("io_failed", format!("{}: {err}", path.display()))
        })
}

fn host_platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    }
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .or_else(|| {
            world
                .get_resource::<ExtensionRegistry>()
                .and_then(|reg| reg.inputs().project_dir.clone())
        })
}

/// Scans `<user dir>/extensions/` for installed add-on packages containing `regia-plugin.toml`.
#[must_use]
pub fn scan_installed_addons(
    dir: &Path,
    engine: &Version,
    project_enabled: &[String],
    project_disabled: &[String],
    start_on_open: &[String],
) -> Vec<ManagedAddon> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            !s.starts_with('.') && s != "target"
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();

    let mut addons = Vec::new();
    for pkg_dir in dirs {
        let manifest_path = pkg_dir.join("regia-plugin.toml");
        let Ok(bytes) = std::fs::read(&manifest_path) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes.clone()) else {
            continue;
        };
        let Ok(manifest) = ExtensionManifest::parse(&text) else {
            continue;
        };
        let editor_tools = parse_package_editor_tools(&pkg_dir, &text);
        let tool_req = editor_tools.first().and_then(|tool_id| {
            let candidate = pkg_dir.join("tools").join(format!("{tool_id}{MANIFEST_SUFFIX}"));
            read_tool_requires_regia(&candidate)
        });
        let version_check = check_engine_range(
            engine,
            manifest.engine_min.as_ref(),
            manifest.engine_max.as_ref(),
            tool_req.as_deref(),
        );
        let is_disabled = project_disabled.contains(&manifest.id);
        let is_enabled = !is_disabled && (project_enabled.contains(&manifest.id) || manifest.auto_enable);
        let state = if version_check.status == VersionCheckStatus::Incompatible {
            "incompatible".to_owned()
        } else if is_disabled {
            "disabled".to_owned()
        } else if is_enabled {
            "enabled".to_owned()
        } else {
            "available".to_owned()
        };
        let starts =
            start_on_open.contains(&manifest.id) || editor_tools.iter().any(|t| start_on_open.contains(t));
        addons.push(ManagedAddon {
            id: manifest.id.clone(),
            name: if manifest.name.is_empty() {
                manifest.id.clone()
            } else {
                manifest.name.clone()
            },
            version: manifest.version.to_string(),
            publisher: manifest.publisher.clone(),
            licence: manifest.licence.clone(),
            description: manifest.description.clone(),
            source: AddonSource::Installed,
            state,
            enabled: is_enabled,
            version_check,
            start_on_open: starts,
            editor_tools,
            path: pkg_dir,
            in_registry: false,
            manifest_hash: blake3::hash(&bytes).to_hex().to_string(),
        });
    }
    addons
}

/// Collects every extension and user-installed add-on managed by the Extensions panel (R2),
/// deduplicated by id and sorted deterministically.
#[must_use]
pub fn list_managed_addons(world: &World) -> Vec<ManagedAddon> {
    let engine = editor_version(world);
    let project = project_root(world);
    let user_ext_dir = user_extensions_dir(world);

    let (enabled_list, disabled_list, start_list) = match project.as_deref() {
        Some(root) => {
            let path = root.join("Regia.toml");
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let config = ExtensionsConfig::from_project_toml(&text).unwrap_or_default();
            let (en, dis) = config.effective_lists(host_platform_name());
            let (start, _) = parse_start_on_open(&text).unwrap_or_default();
            (en, dis, start)
        }
        None => (Vec::new(), Vec::new(), Vec::new()),
    };

    let mut by_id: BTreeMap<String, ManagedAddon> = BTreeMap::new();

    if let Some(dir) = user_ext_dir.as_deref() {
        for addon in scan_installed_addons(dir, &engine, &enabled_list, &disabled_list, &start_list) {
            by_id.insert(addon.id.clone(), addon);
        }
    }

    if let Some(registry) = world.get_resource::<ExtensionRegistry>() {
        let engine_ext_dir = world
            .get_resource::<crate::extension::host::DynamicExtensions>()
            .and_then(|d| d.engine_dir.as_ref().map(|e| e.join("extensions")));
        for discovered in &registry.inputs().discovery.manifests {
            let m = &discovered.manifest;
            let pkg_dir = PathBuf::from(&discovered.path);
            let source = if user_ext_dir.as_deref().is_some_and(|u| pkg_dir.starts_with(u)) {
                AddonSource::Installed
            } else if engine_ext_dir.as_deref().is_some_and(|e| pkg_dir.starts_with(e)) {
                AddonSource::Engine
            } else {
                AddonSource::Project
            };
            let state = registry.state(&m.id).map_or("available", |s| s.name()).to_owned();
            let has_incompat_diag = registry
                .diagnostics()
                .into_iter()
                .find(|d| d.id == m.id && d.code == "engine_incompatible");
            let mut version_check =
                check_engine_range(&engine, m.engine_min.as_ref(), m.engine_max.as_ref(), None);
            if let Some(diag) = has_incompat_diag {
                version_check.status = VersionCheckStatus::Incompatible;
                version_check.reason = Some(diag.message.clone());
            }
            let plugin_text = std::fs::read_to_string(pkg_dir.join("regia-plugin.toml")).unwrap_or_default();
            let editor_tools = parse_package_editor_tools(&pkg_dir, &plugin_text);
            let is_disabled = disabled_list.contains(&m.id) || state == "disabled";
            let is_enabled =
                !is_disabled && (state == "active" || enabled_list.contains(&m.id) || m.auto_enable);
            let starts = start_list.contains(&m.id) || editor_tools.iter().any(|t| start_list.contains(t));
            by_id.insert(
                m.id.clone(),
                ManagedAddon {
                    id: m.id.clone(),
                    name: if m.name.is_empty() {
                        m.id.clone()
                    } else {
                        m.name.clone()
                    },
                    version: m.version.to_string(),
                    publisher: m.publisher.clone(),
                    licence: m.licence.clone(),
                    description: m.description.clone(),
                    source,
                    state,
                    enabled: is_enabled,
                    version_check,
                    start_on_open: starts,
                    editor_tools,
                    path: pkg_dir,
                    in_registry: true,
                    manifest_hash: discovered.hash.clone(),
                },
            );
        }
    }

    by_id.into_values().collect()
}

/// Enables or disables `id` in the open project's `Regia.toml [extensions]` table.
///
/// # Errors
///
/// Returns an [`RpcError`] when `id` is unknown, no project is open, or `Regia.toml` cannot be
/// edited.
pub fn set_addon_enabled(world: &mut World, id: &str, enable: bool) -> Result<Value, RpcError> {
    let in_registry = world
        .get_resource::<ExtensionRegistry>()
        .is_some_and(|reg| reg.discovered(id).is_some());
    if in_registry {
        if enable {
            let grant = world
                .get_resource::<ExtensionRegistry>()
                .and_then(|reg| reg.info_json(id))
                .map(|info| crate::extension::panel::grants_needed(&info))
                .unwrap_or_default();
            return regia_agent::plugins::enable(world, &json!({ "id": id, "grant": grant }));
        }
        return regia_agent::plugins::disable(world, &json!({ "id": id }));
    }

    let managed = list_managed_addons(world)
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| {
            AddonError::new(
                "addon_not_installed",
                format!("no extension or installed add-on has id `{id}`"),
            )
            .into_rpc(id)
        })?;
    if enable && managed.version_check.status == VersionCheckStatus::Incompatible {
        let reason = managed
            .version_check
            .reason
            .unwrap_or_else(|| "outside declared Regia version range".to_owned());
        return Err(AddonError::new("engine_incompatible", reason).into_rpc(id));
    }
    let Some(root) = project_root(world) else {
        return Err(AddonError::new(
            "addon_project_required",
            "open a project to enable or disable add-ons in Regia.toml",
        )
        .into_rpc(id));
    };
    let path = root.join("Regia.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(AddonError::new("io_failed", format!("{}: {err}", path.display())).into_rpc(id));
        }
    };
    let edited = project::set_enabled(&text, id, enable, None)
        .map_err(|e| AddonError::new("manifest_invalid", e.0).into_rpc(id))?;
    write_atomic(&path, edited.as_bytes()).map_err(|e| e.into_rpc(id))?;
    Ok(json!({
        "id": id,
        "enabled": enable,
        "restart_required": false,
    }))
}

/// Updates an installed user-level add-on from a local directory path (no network, no
/// marketplace).
///
/// # Errors
///
/// Returns [`AddonError`] with one of `addon_network_disabled`, `addon_not_installed`,
/// `addon_source_not_found`, `addon_id_mismatch`, `addon_update_unsupported`,
/// `manifest_invalid`, `manifest_too_new`, `path_escape`, `engine_incompatible` or `io_failed`.
pub fn update_addon(world: &mut World, id: &str, source_raw: &str) -> Result<AddonUpdateOutcome, AddonError> {
    let source_trimmed = source_raw.trim();
    if source_trimmed.is_empty() {
        return Err(AddonError::new(
            "addon_source_not_found",
            "provide a local directory or archive path to update from",
        ));
    }
    if is_network_source(source_trimmed) {
        return Err(AddonError::new(
            "addon_network_disabled",
            "network updates and marketplaces are not supported; pass a local directory or archive path",
        ));
    }
    if !valid_extension_id(id) {
        return Err(AddonError::new(
            "manifest_invalid",
            format!("`{id}` is not a valid extension id ([a-z][a-z0-9_]{{1,31}})"),
        ));
    }
    let Some(user_dir) = user_extensions_dir(world) else {
        return Err(AddonError::new(
            "addon_not_installed",
            "no user extensions directory is configured on this host",
        ));
    };
    let installed_dir = user_dir.join(id);
    let old_manifest_path = installed_dir.join("regia-plugin.toml");
    if !old_manifest_path.is_file() {
        return Err(AddonError::new(
            "addon_not_installed",
            format!("add-on `{id}` is not installed under {}", user_dir.display()),
        ));
    }
    let source = Path::new(source_trimmed);
    if let Some(updater) = world
        .get_resource::<AddonManagerConfig>()
        .and_then(|cfg| cfg.updater.clone())
    {
        let outcome = updater(id, source, &user_dir)?;
        refresh_tools_if_present(world);
        return Ok(outcome);
    }

    if !source.exists() {
        return Err(AddonError::new(
            "addon_source_not_found",
            format!("update source does not exist: {}", source.display()),
        ));
    }
    if !source.is_dir() {
        return Err(AddonError::new(
            "addon_update_unsupported",
            format!(
                "archive `{}` cannot be unpacked directly here; pass an unpacked local directory or run `regia plugin update {id} {}`",
                source.display(),
                source.display()
            ),
        ));
    }

    let old_bytes = std::fs::read(&old_manifest_path)
        .map_err(|e| AddonError::new("io_failed", format!("{}: {e}", old_manifest_path.display())))?;
    let old_text = String::from_utf8(old_bytes.clone())
        .map_err(|_| AddonError::new("manifest_invalid", "installed regia-plugin.toml is not UTF-8"))?;
    let old_manifest =
        ExtensionManifest::parse(&old_text).map_err(|e| AddonError::new(e.code(), e.to_string()))?;
    let old_hash = blake3::hash(&old_bytes).to_hex().to_string();

    let new_manifest_path = source.join("regia-plugin.toml");
    let new_bytes = std::fs::read(&new_manifest_path).map_err(|e| {
        AddonError::new(
            "manifest_invalid",
            format!(
                "source has no readable regia-plugin.toml ({}): {e}",
                new_manifest_path.display()
            ),
        )
    })?;
    let new_text = String::from_utf8(new_bytes.clone())
        .map_err(|_| AddonError::new("manifest_invalid", "source regia-plugin.toml is not UTF-8"))?;
    let new_manifest =
        ExtensionManifest::parse(&new_text).map_err(|e| AddonError::new(e.code(), e.to_string()))?;
    if new_manifest.id != id {
        return Err(AddonError::new(
            "addon_id_mismatch",
            format!(
                "source manifest declares id `{}`, expected `{id}`",
                new_manifest.id
            ),
        ));
    }
    let engine = editor_version(world);
    let editor_tools = parse_package_editor_tools(source, &new_text);
    let tool_req = editor_tools.first().and_then(|tool_id| {
        let candidate = source.join("tools").join(format!("{tool_id}{MANIFEST_SUFFIX}"));
        read_tool_requires_regia(&candidate)
    });
    let version_check = check_engine_range(
        &engine,
        new_manifest.engine_min.as_ref(),
        new_manifest.engine_max.as_ref(),
        tool_req.as_deref(),
    );
    if version_check.status == VersionCheckStatus::Incompatible {
        return Err(AddonError::new(
            "engine_incompatible",
            version_check
                .reason
                .unwrap_or_else(|| format!("add-on `{id}` is incompatible with editor {engine}")),
        ));
    }

    let mut warnings = Vec::new();
    let new_hash = blake3::hash(&new_bytes).to_hex().to_string();
    if old_manifest.publisher != new_manifest.publisher {
        warnings.push(format!(
            "publisher_changed: {:?} -> {:?}",
            old_manifest.publisher, new_manifest.publisher
        ));
    }
    if old_hash != new_hash {
        warnings.push("hash_changed".to_owned());
    }

    let pid = std::process::id();
    let staging = user_dir.join(format!(".{id}.update-{pid}"));
    let backup = user_dir.join(format!(".{id}.backup-{pid}"));
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_dir_all(&backup);
    if let Err(err) = copy_dir_no_symlinks(source, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&installed_dir, &backup) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(AddonError::new(
            "io_failed",
            format!("cannot back up {}: {err}", installed_dir.display()),
        ));
    }
    if let Err(err) = std::fs::rename(&staging, &installed_dir) {
        let _ = std::fs::rename(&backup, &installed_dir);
        let _ = std::fs::remove_dir_all(&staging);
        return Err(AddonError::new(
            "io_failed",
            format!("cannot swap {}: {err}", installed_dir.display()),
        ));
    }
    let _ = std::fs::remove_dir_all(&backup);

    refresh_tools_if_present(world);
    Ok(AddonUpdateOutcome {
        id: id.to_owned(),
        old_version: old_manifest.version.to_string(),
        new_version: new_manifest.version.to_string(),
        publisher: new_manifest.publisher,
        version_check,
        warnings,
        path: installed_dir,
    })
}

fn refresh_tools_if_present(world: &mut World) {
    let project = project_root(world);
    if let Some(mut host) = world.get_resource_mut::<ToolHost>() {
        host.refresh(project.as_deref());
    }
}

fn copy_dir_no_symlinks(src: &Path, dst: &Path) -> Result<(), AddonError> {
    std::fs::create_dir_all(dst)
        .map_err(|e| AddonError::new("io_failed", format!("{}: {e}", dst.display())))?;
    let entries = std::fs::read_dir(src)
        .map_err(|e| AddonError::new("io_failed", format!("{}: {e}", src.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| AddonError::new("io_failed", format!("{}: {e}", src.display())))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == "target" {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|e| AddonError::new("io_failed", format!("{}: {e}", entry.path().display())))?;
        if file_type.is_symlink() {
            return Err(AddonError::new(
                "path_escape",
                format!(
                    "symlinks are not permitted in add-on packages: {}",
                    entry.path().display()
                ),
            ));
        }
        let target = dst.join(&name);
        if file_type.is_dir() {
            copy_dir_no_symlinks(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target).map_err(|e| {
                AddonError::new(
                    "io_failed",
                    format!("{} -> {}: {e}", entry.path().display(), target.display()),
                )
            })?;
        }
    }
    Ok(())
}

/// Computes the R6 start-on-open plan for `project`: only installed (user-level or packaged)
/// add-ons may start; project manifests are always refused, and safe mode skips everything.
#[must_use]
pub fn plan_start_on_open(world: &World, project: &Path, host: &ToolHost) -> StartOnOpenPlan {
    let safe_mode = crate::safe_mode::enabled(world);
    let (configured, disabled) = read_project_start_on_open(project).unwrap_or_default();
    if safe_mode {
        return StartOnOpenPlan {
            skipped: configured
                .iter()
                .map(|id| StartOnOpenSkip {
                    id: id.clone(),
                    reason: "safe_mode",
                })
                .collect(),
            configured,
            eligible: Vec::new(),
            safe_mode: true,
        };
    }

    let engine = editor_version(world);
    let installed_addons: BTreeMap<String, ManagedAddon> = user_extensions_dir(world)
        .as_deref()
        .map(|dir| scan_installed_addons(dir, &engine, &[], &disabled, &configured))
        .unwrap_or_default()
        .into_iter()
        .map(|a| (a.id.clone(), a))
        .collect();

    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    let mut planned: BTreeSet<String> = BTreeSet::new();

    for id in &configured {
        if disabled.contains(id) {
            skipped.push(StartOnOpenSkip {
                id: id.clone(),
                reason: "disabled",
            });
            continue;
        }
        // Refuse any tool whose active manifest comes from the project itself.
        if let Some(tool) = host.find(id) {
            if tool.source == ManifestSource::Project {
                skipped.push(StartOnOpenSkip {
                    id: id.clone(),
                    reason: "project_manifest_refused",
                });
                continue;
            }
            if tool.manifest.is_err() {
                skipped.push(StartOnOpenSkip {
                    id: id.clone(),
                    reason: "manifest_invalid",
                });
                continue;
            }
            if host.status(id).is_live() {
                skipped.push(StartOnOpenSkip {
                    id: id.clone(),
                    reason: "already_running",
                });
                continue;
            }
            if planned.insert(id.clone()) {
                eligible.push(id.clone());
            }
            continue;
        }

        // Otherwise check installed user add-on packages in `<user dir>/extensions/<id>/`.
        if let Some(addon) = installed_addons.get(id) {
            if addon.version_check.status == VersionCheckStatus::Incompatible {
                skipped.push(StartOnOpenSkip {
                    id: id.clone(),
                    reason: "engine_incompatible",
                });
                continue;
            }
            if addon.editor_tools.is_empty() {
                skipped.push(StartOnOpenSkip {
                    id: id.clone(),
                    reason: "no_editor_tool",
                });
                continue;
            }
            for tool_id in &addon.editor_tools {
                if let Some(found) = host.find(tool_id) {
                    if found.source == ManifestSource::Project {
                        skipped.push(StartOnOpenSkip {
                            id: tool_id.clone(),
                            reason: "project_manifest_refused",
                        });
                        continue;
                    }
                    if host.status(tool_id).is_live() {
                        skipped.push(StartOnOpenSkip {
                            id: tool_id.clone(),
                            reason: "already_running",
                        });
                        continue;
                    }
                    if planned.insert(tool_id.clone()) {
                        eligible.push(tool_id.clone());
                    }
                } else {
                    skipped.push(StartOnOpenSkip {
                        id: tool_id.clone(),
                        reason: "not_installed",
                    });
                }
            }
            continue;
        }

        skipped.push(StartOnOpenSkip {
            id: id.clone(),
            reason: "not_installed",
        });
    }

    StartOnOpenPlan {
        configured,
        eligible,
        skipped,
        safe_mode: false,
    }
}

// ---------------------------------------------------------------------------------------------
// Agent protocol surface

fn schema(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    mutating: bool,
    permission: Permission,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating,
        permission,
    }
}

fn str_param<'a>(params: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` (a string) is required")))
}

fn addon_list_handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let refresh = params.get("refresh").and_then(Value::as_bool).unwrap_or(false);
    if refresh {
        refresh_tools_if_present(world);
    }
    let addons: Vec<Value> = list_managed_addons(world)
        .iter()
        .map(ManagedAddon::to_json)
        .collect();
    let engine_version = editor_version(world).to_string();
    let user_dir = user_extensions_dir(world).map(|p| p.display().to_string());
    Ok(json!({
        "addons": addons,
        "engine_version": engine_version,
        "user_extensions_dir": user_dir,
    }))
}

fn addon_set_enabled_handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "id")?;
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::invalid_params("`enabled` (a boolean) is required"))?;
    set_addon_enabled(world, id, enabled)
}

fn addon_update_handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "id")?;
    let source = str_param(params, "source")?;
    update_addon(world, id, source)
        .map(|outcome| outcome.to_json())
        .map_err(|err| err.into_rpc(id))
}

fn start_on_open_get_handler(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let project = project_root(world);
    let safe_mode = crate::safe_mode::enabled(world);
    let Some(root) = project else {
        return Ok(StartOnOpenPlan {
            safe_mode,
            ..StartOnOpenPlan::default()
        }
        .to_json());
    };
    {
        let mut host = world.get_resource_or_insert_with(ToolHost::default);
        host.ensure_discovered(Some(&root));
    }
    let host = world.resource::<ToolHost>();
    Ok(plan_start_on_open(world, &root, host).to_json())
}

fn start_on_open_set_handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let items = params
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("`ids` (an array of strings) is required"))?;
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("every entry of `ids` must be a string"))?;
        ids.push(id.to_owned());
    }
    let Some(root) = project_root(world) else {
        return Err(AddonError::new(
            "addon_project_required",
            "open a project to edit Regia.toml [extensions] start_on_open",
        )
        .into_rpc(""));
    };
    write_project_start_on_open(&root, &ids).map_err(|e| e.into_rpc(""))?;
    {
        let mut host = world.get_resource_or_insert_with(ToolHost::default);
        host.ensure_discovered(Some(&root));
    }
    let host = world.resource::<ToolHost>();
    Ok(plan_start_on_open(world, &root, host).to_json())
}

/// The add-on manager and start-on-open agent methods (`editor.addon_*`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            schema(
                "editor.addon_list",
                "addon_list",
                "List extensions and installed out-of-process add-ons with version, publisher, local version-check state, enable state and start-on-open status.",
                &[ParamSchema {
                    name: "refresh",
                    kind: "boolean",
                    required: false,
                    description: "Re-read tool manifests before listing.",
                }],
                "{ addons: [{id, name, version, publisher, licence, description, source, state, enabled, version_check, start_on_open, editor_tools, path, in_registry, manifest_hash}], engine_version, user_extensions_dir }",
                false,
                Permission::Read,
            ),
            addon_list_handler as Handler,
        ),
        (
            schema(
                "editor.addon_set_enabled",
                "addon_set_enabled",
                "Enable or disable an extension or installed out-of-process add-on in Regia.toml [extensions].",
                &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "The extension or add-on id.",
                    },
                    ParamSchema {
                        name: "enabled",
                        kind: "boolean",
                        required: true,
                        description: "True to enable, false to disable.",
                    },
                ],
                "{ id, enabled, restart_required }",
                true,
                Permission::Build,
            ),
            addon_set_enabled_handler as Handler,
        ),
        (
            schema(
                "editor.addon_update",
                "addon_update",
                "Update an installed user-level add-on from a local directory path (no network, no marketplace).",
                &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "The installed add-on id.",
                    },
                    ParamSchema {
                        name: "source",
                        kind: "string",
                        required: true,
                        description: "Local directory path holding the updated package (network URLs are refused).",
                    },
                ],
                "{ id, old_version, new_version, publisher, version_check, warnings, path }",
                true,
                Permission::Build,
            ),
            addon_update_handler as Handler,
        ),
        (
            schema(
                "editor.addon_start_on_open_get",
                "addon_start_on_open_get",
                "Inspect the project's Regia.toml [extensions] start_on_open allowlist, eligible installed add-ons, skipped entries and safe-mode state.",
                &[],
                "{ configured: [id], eligible: [id], skipped: [{id, reason}], safe_mode }",
                false,
                Permission::Read,
            ),
            start_on_open_get_handler as Handler,
        ),
        (
            schema(
                "editor.addon_start_on_open_set",
                "addon_start_on_open_set",
                "Set the project's Regia.toml [extensions] start_on_open allowlist (only installed add-ons start; project manifests are refused and safe mode skips all).",
                &[ParamSchema {
                    name: "ids",
                    kind: "array",
                    required: true,
                    description: "Add-on or tool ids to start when this project opens.",
                }],
                "{ configured: [id], eligible: [id], skipped: [{id, reason}], safe_mode }",
                true,
                Permission::Build,
            ),
            start_on_open_set_handler as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_engine_range_classifies_compatible_incompatible_and_unchecked() {
        let v094 = Version::new(0, 9, 4);
        let min = Version::new(0, 9, 0);
        let max = Version::new(0, 9, 9);
        assert_eq!(
            check_engine_range(&v094, Some(&min), Some(&max), None).status,
            VersionCheckStatus::Compatible
        );
        let too_low = Version::new(0, 8, 1);
        let low = check_engine_range(&too_low, Some(&min), Some(&max), None);
        assert_eq!(low.status, VersionCheckStatus::Incompatible);
        assert!(
            low.reason
                .as_deref()
                .is_some_and(|r| r.contains("below min_version"))
        );

        let too_high = Version::new(0, 10, 0);
        let high = check_engine_range(&too_high, Some(&min), Some(&max), None);
        assert_eq!(high.status, VersionCheckStatus::Incompatible);
        assert!(
            high.reason
                .as_deref()
                .is_some_and(|r| r.contains("above max_version"))
        );

        assert_eq!(
            check_engine_range(&v094, None, None, None).status,
            VersionCheckStatus::Unchecked
        );

        let req_ok = check_engine_range(&v094, None, None, Some(">=0.9.4, <0.10"));
        assert_eq!(req_ok.status, VersionCheckStatus::Compatible);
        let req_bad = check_engine_range(&too_low, None, None, Some(">=0.9.4, <0.10"));
        assert_eq!(req_bad.status, VersionCheckStatus::Incompatible);
    }

    #[test]
    fn set_start_on_open_preserves_comments_and_other_extension_keys() {
        let orig = "# Project manifest\n[project]\nname = \"Demo\"\n\n[extensions]\nenabled = [\"alpha\"]\n";
        let edited = set_start_on_open_text(orig, &["beta".to_owned(), "gamma".to_owned()]).expect("edit");
        assert!(edited.contains("# Project manifest"));
        assert!(edited.contains("enabled = [\"alpha\"]"));
        let (parsed, _) = parse_start_on_open(&edited).expect("parse");
        assert_eq!(parsed, ["beta", "gamma"]);
        let config = ExtensionsConfig::from_project_toml(&edited).expect("config still parses");
        assert_eq!(config.enabled, ["alpha"]);
    }

    #[test]
    fn network_sources_are_detected() {
        assert!(is_network_source("https://example.invalid/addon.tar.gz"));
        assert!(is_network_source("HTTP://127.0.0.1/pkg"));
        assert!(!is_network_source("/tmp/local-addon"));
        assert!(!is_network_source("./addons/my_addon"));
    }
}
