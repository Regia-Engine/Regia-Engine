// SPDX-License-Identifier: MPL-2.0
//! Tool manifests (ADR-1523): one `<id>.tool.toml` per out-of-process editor tool, saying how to
//! launch it, what its scoped token may call, which methods it answers and what its panel shows.
//!
//! Manifests are found in the project (`<project>/.regia/tools/`), the user directory
//! (`<user dir>/tools/`), then editor-tool files of enabled out-of-process add-ons, then every
//! directory of `REGIA_TOOL_PATH`. The first manifest of an id wins, so a project or user file
//! overrides a packaged copy. A manifest that does not parse or validate is listed with its
//! error and never stops the editor.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_agent::schema::Permission;
use serde::Deserialize;
use serde_json::{Value, json};

/// The newest manifest format this editor reads.
pub const MANIFEST_FORMAT: u32 = 2;

/// The oldest manifest format this editor reads. Format 1 is read unchanged: the keys format 2
/// added are unknown keys there, refused as before.
pub const MIN_MANIFEST_FORMAT: u32 = 1;

/// The `[launch]` keys format 2 added (ADR-15345); a format-1 manifest that sets one is refused.
pub const FORMAT_2_LAUNCH_KEYS: [&str; 3] = ["restart", "heartbeat_secs", "limits"];

/// Shortest and longest `launch.heartbeat_secs`.
pub const HEARTBEAT_SECS: std::ops::RangeInclusive<u64> = 5..=3600;

/// Smallest and largest `launch.limits.memory_mb`.
pub const MEMORY_MB: std::ops::RangeInclusive<u64> = 16..=1_048_576;

/// Smallest and largest `launch.limits.cpu_secs`.
pub const CPU_SECS: std::ops::RangeInclusive<u64> = 1..=604_800;

/// Whether the editor relaunches a tool that crashed (`launch.restart`, format 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    /// A crashed tool stays crashed until it is launched again (the default).
    #[default]
    Never,
    /// A crashed tool is relaunched after 1 s, 5 s and 30 s; after a third crash in a row it
    /// stays crashed.
    OnCrash,
}

impl RestartPolicy {
    /// The manifest spelling: `never` or `on-crash`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::OnCrash => "on-crash",
        }
    }
}

/// Per-tool resource limits (`launch.limits`, format 2), applied where the OS supports them:
/// rlimits on Linux and macOS, the tool's job object on Windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolLimits {
    /// Most memory the tool may use, in MiB (address space on Linux and macOS, committed
    /// memory of the whole job on Windows).
    #[serde(default)]
    pub memory_mb: Option<u64>,
    /// Most CPU time the tool may use, in seconds (per process on Linux and macOS, the whole
    /// job's user time on Windows).
    #[serde(default)]
    pub cpu_secs: Option<u64>,
}

impl ToolLimits {
    /// Whether any limit is set.
    #[must_use]
    pub fn any(&self) -> bool {
        self.memory_mb.is_some() || self.cpu_secs.is_some()
    }
}

/// Format-2 table names this reader accepts. A format-1 manifest that sets one is refused.
/// The list is separate from the format-1 reader so other format-2 keys merge by concatenation.
pub const FORMAT_2_REQUIRES_KEYS: &[&str] = &["requires"];

/// The file name suffix of a manifest: `<id>.tool.toml`.
pub const MANIFEST_SUFFIX: &str = ".tool.toml";

/// Extra manifest directories, separated like `PATH`.
pub const TOOL_PATH_ENV: &str = "REGIA_TOOL_PATH";

/// Environment variables the launcher sets; a manifest's `[launch.env]` may not set them.
pub const RESERVED_ENV_PREFIX: &str = "REGIA_TOOL_";

/// Most entries in each manifest list (`args`, `methods`, `provides`, `params`, `env`).
pub const MAX_LIST: usize = 64;

/// Longest id or method name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;

/// How to start the tool.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolLaunch {
    /// The program: an absolute path, a path relative to the manifest's directory (it has a
    /// separator), or a bare name looked up on `PATH`.
    pub program: String,
    /// Its arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// The working directory, relative to the manifest's directory (default: that directory).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Extra environment variables (never `REGIA_TOOL_*` or `REGIA_PROJECT_DIR`).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Launch when the editor opens a project. Honored for manifests outside the project only.
    #[serde(default)]
    pub autostart: bool,
    /// Relaunch the tool when it crashes (format 2; default `never`).
    #[serde(default)]
    pub restart: RestartPolicy,
    /// The tool must make a request on its token at least this often, in seconds, or the
    /// editor counts it as hung and kills it (format 2; default: no heartbeat check). A tool
    /// that long-polls `editor.tool_poll` meets it while its poll waits.
    #[serde(default)]
    pub heartbeat_secs: Option<u64>,
    /// Resource limits (format 2; default: none).
    #[serde(default)]
    pub limits: ToolLimits,
}

/// What the tool's token may call (the project's `.regia/agent.toml` still applies on top).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolScopeSpec {
    /// Permission names: `read`, `edit_scene`, `play`, `assets` (never `tools`).
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Engine method patterns: exact names, prefixes ending in `*`, or `*`.
    #[serde(default)]
    pub methods: Vec<String>,
}

/// One parameter of a provided method (the `agent.schema` row shape).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedParam {
    /// Parameter name.
    pub name: String,
    /// JSON type: `object`, `array`, `string`, `number`, `boolean` or `any` (default).
    #[serde(default = "any_kind")]
    pub kind: String,
    /// Whether a call must pass it.
    #[serde(default)]
    pub required: bool,
    /// What it does.
    #[serde(default)]
    pub description: String,
}

fn any_kind() -> String {
    "any".to_string()
}

fn read_permission() -> String {
    "read".to_string()
}

/// A method the tool answers, called through `editor.tool_call`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedMethod {
    /// Method name (`[a-z0-9_.]`, e.g. `pick.list`).
    pub name: String,
    /// One line on what it does.
    #[serde(default)]
    pub description: String,
    /// The permission a caller needs: `read` (default), `edit_scene`, `play` or `assets`.
    #[serde(default = "read_permission")]
    pub permission: String,
    /// Its parameters.
    #[serde(default)]
    pub params: Vec<ProvidedParam>,
}

impl ProvidedMethod {
    /// The declared permission (validated manifests always have one).
    #[must_use]
    pub fn permission(&self) -> Permission {
        Permission::from_name(&self.permission).unwrap_or(Permission::Read)
    }

    /// The method as `editor.tool_methods` lists it.
    #[must_use]
    pub fn to_json(&self, tool: &str) -> Value {
        json!({
            "tool": tool,
            "name": self.name,
            "qualified": qualified_name(tool, &self.name),
            "description": self.description,
            "permission": self.permission,
            "params": self.params.iter().map(|p| json!({
                "name": p.name,
                "kind": p.kind,
                "required": p.required,
                "description": p.description,
            })).collect::<Vec<_>>(),
        })
    }
}

/// What the Tools panel shows for the tool besides its own view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolPanelSpec {
    /// The panel heading (default: the tool's name).
    #[serde(default)]
    pub title: Option<String>,
    /// A page the panel offers to open in the browser (`http` or `https` only).
    #[serde(default)]
    pub url: Option<String>,
}

/// Optional engine-version constraint on a format-2 manifest (`[requires]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRequires {
    /// A semver range the editor version must satisfy, for example `>=0.9.4, <0.10`.
    /// Absent or empty means the tool runs on any editor version.
    #[serde(default)]
    pub regia: Option<String>,
}

/// One parsed and validated `<id>.tool.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolManifest {
    /// The format version ([`MIN_MANIFEST_FORMAT`] to [`MANIFEST_FORMAT`]).
    pub format: u32,
    /// Unique id (`[a-z0-9_-]`, 1-64 bytes); the file is `<id>.tool.toml`.
    pub id: String,
    /// Display name (default: the id).
    #[serde(default)]
    pub name: String,
    /// The tool's own version, shown in the panel.
    #[serde(default)]
    pub version: String,
    /// One line on what it is.
    #[serde(default)]
    pub description: String,
    /// How to start it.
    pub launch: ToolLaunch,
    /// What its token may call.
    #[serde(default)]
    pub scope: ToolScopeSpec,
    /// The methods it answers.
    #[serde(default)]
    pub provides: Vec<ProvidedMethod>,
    /// Panel settings.
    #[serde(default)]
    pub panel: ToolPanelSpec,
    /// Engine version this tool runs on. A format-1 file that sets it is refused before deserialize.
    #[serde(default)]
    pub requires: ToolRequires,
}

impl ToolManifest {
    /// Parses and validates manifest text.
    ///
    /// # Errors
    ///
    /// The first problem found, as a sentence naming the key.
    pub fn parse(text: &str) -> Result<Self, String> {
        // Read the format first, so a newer manifest says so instead of failing on a new key.
        let value: toml::Value = toml::from_str(text).map_err(|e| format!("TOML parse error: {e}"))?;
        let format = match value.get("format").and_then(toml::Value::as_integer) {
            Some(format) if format > i64::from(MANIFEST_FORMAT) => {
                return Err(format!(
                    "format {format} is newer than this editor reads ({MANIFEST_FORMAT}); update the editor"
                ));
            }
            Some(format) if format >= i64::from(MIN_MANIFEST_FORMAT) => format,
            Some(format) => {
                return Err(format!(
                    "format {format} is not a manifest format (use {MANIFEST_FORMAT})"
                ));
            }
            None => return Err(format!("`format = {MANIFEST_FORMAT}` is missing")),
        };
        // Format 1 refuses every key it did not define, so the format-2 keys stay unknown there.
        if format < 2
            && let Some(key) = format_2_key_present(&value)
        {
            return Err(format!("format 1 sets format-2 key `{key}`; use format = 2"));
        }
        if format < 2
            && let Some(launch) = value.get("launch").and_then(toml::Value::as_table)
            && let Some(key) = FORMAT_2_LAUNCH_KEYS.iter().find(|k| launch.contains_key(**k))
        {
            return Err(format!(
                "invalid manifest: unknown field `{key}` in [launch] for format 1; it needs `format = 2`"
            ));
        }
        let mut manifest: Self = toml::from_str(text).map_err(|e| format!("invalid manifest: {e}"))?;
        manifest.validate()?;
        if manifest.name.is_empty() {
            manifest.name = manifest.id.clone();
        }
        Ok(manifest)
    }

    /// Reads, parses and validates `path`; the file name must be `<id>.tool.toml`.
    ///
    /// # Errors
    ///
    /// The read error or the first problem found.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let manifest = Self::parse(&text)?;
        let file = path.file_name().and_then(|f| f.to_str()).unwrap_or_default();
        let expected = format!("{}{MANIFEST_SUFFIX}", manifest.id);
        if file != expected {
            return Err(format!(
                "the file of tool `{}` must be named {expected}, not {file}",
                manifest.id
            ));
        }
        Ok(manifest)
    }

    /// The panel heading.
    #[must_use]
    pub fn title(&self) -> &str {
        self.panel.title.as_deref().unwrap_or(&self.name)
    }

    /// The declared method `name`.
    #[must_use]
    pub fn provided(&self, name: &str) -> Option<&ProvidedMethod> {
        self.provides.iter().find(|m| m.name == name)
    }

    /// The scope's permissions (validated manifests have only known names).
    #[must_use]
    pub fn scope_permissions(&self) -> Vec<Permission> {
        self.scope
            .permissions
            .iter()
            .filter_map(|name| Permission::from_name(name))
            .collect()
    }

    fn validate(&self) -> Result<(), String> {
        if !valid_id(&self.id) {
            return Err(format!(
                "`id` \"{}\" must be 1-{MAX_NAME_BYTES} bytes of a-z, 0-9, `_` and `-`",
                self.id
            ));
        }
        if self.launch.program.trim().is_empty() {
            return Err("`launch.program` is empty".into());
        }
        if let Some(secs) = self.launch.heartbeat_secs
            && !HEARTBEAT_SECS.contains(&secs)
        {
            return Err(format!(
                "`launch.heartbeat_secs` is {secs}; it must be {}-{}",
                HEARTBEAT_SECS.start(),
                HEARTBEAT_SECS.end()
            ));
        }
        if let Some(mb) = self.launch.limits.memory_mb
            && !MEMORY_MB.contains(&mb)
        {
            return Err(format!(
                "`launch.limits.memory_mb` is {mb}; it must be {}-{}",
                MEMORY_MB.start(),
                MEMORY_MB.end()
            ));
        }
        if let Some(secs) = self.launch.limits.cpu_secs
            && !CPU_SECS.contains(&secs)
        {
            return Err(format!(
                "`launch.limits.cpu_secs` is {secs}; it must be {}-{}",
                CPU_SECS.start(),
                CPU_SECS.end()
            ));
        }
        check_len("launch.args", self.launch.args.len())?;
        check_len("launch.env", self.launch.env.len())?;
        check_len("scope.methods", self.scope.methods.len())?;
        check_len("scope.permissions", self.scope.permissions.len())?;
        check_len("provides", self.provides.len())?;
        for key in self.launch.env.keys() {
            if key.starts_with(RESERVED_ENV_PREFIX)
                || key == crate::tools::host::PROJECT_DIR_ENV
                || key == crate::tools::host::EDITOR_VERSION_ENV
                || key.is_empty()
            {
                return Err(format!("`launch.env` may not set {key:?}: the launcher sets it"));
            }
        }
        if let Some(range) = &self.requires.regia {
            let trimmed = range.trim();
            if trimmed.is_empty() {
                return Err("`requires.regia` is empty".into());
            }
            if let Err(error) = semver::VersionReq::parse(trimmed) {
                return Err(format!(
                    "`requires.regia` {range:?} is not a semver range: {error}"
                ));
            }
        }
        for name in &self.scope.permissions {
            match Permission::from_name(name) {
                Some(Permission::Tools) => {
                    return Err(
                        "`scope.permissions` may not grant \"tools\": a tool cannot start tools".into(),
                    );
                }
                Some(Permission::Build) => {
                    return Err(
                        "`scope.permissions` may not grant \"build\": a tool cannot change which code loads"
                            .into(),
                    );
                }
                Some(_) => {}
                None => return Err(format!("`scope.permissions` names unknown permission {name:?}")),
            }
        }
        for pattern in &self.scope.methods {
            if !valid_pattern(pattern) {
                return Err(format!(
                    "`scope.methods` pattern {pattern:?} must be a method name, a prefix ending in `*`, or `*`"
                ));
            }
        }
        let mut names = BTreeSet::new();
        for method in &self.provides {
            if !valid_method_name(&method.name) {
                return Err(format!(
                    "`provides` name {:?} must be 1-{MAX_NAME_BYTES} bytes of a-z, 0-9, `_` and `.`, \
                     not starting or ending with `.`",
                    method.name
                ));
            }
            if !names.insert(method.name.as_str()) {
                return Err(format!("`provides` lists {} twice", method.name));
            }
            match Permission::from_name(&method.permission) {
                Some(Permission::Tools | Permission::Build) | None => {
                    return Err(format!(
                        "`provides` {} permission {:?} must be read, edit_scene, play or assets",
                        method.name, method.permission
                    ));
                }
                Some(_) => {}
            }
            check_len("provides.params", method.params.len())?;
            let mut params = BTreeSet::new();
            for param in &method.params {
                if param.name.is_empty() || !params.insert(param.name.as_str()) {
                    return Err(format!(
                        "`provides` {} has an empty or repeated parameter name",
                        method.name
                    ));
                }
                if !matches!(
                    param.kind.as_str(),
                    "object" | "array" | "string" | "number" | "boolean" | "any"
                ) {
                    return Err(format!(
                        "`provides` {} parameter {} kind {:?} must be object, array, string, number, boolean or any",
                        method.name, param.name, param.kind
                    ));
                }
            }
        }
        if let Some(url) = &self.panel.url
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err(format!("`panel.url` {url:?} must start with http:// or https://"));
        }
        Ok(())
    }
}

fn format_2_key_present(value: &toml::Value) -> Option<&'static str> {
    let table = value.as_table()?;
    FORMAT_2_REQUIRES_KEYS
        .iter()
        .copied()
        .find(|key| table.contains_key(*key))
}

fn check_len(key: &str, len: usize) -> Result<(), String> {
    if len > MAX_LIST {
        return Err(format!("`{key}` has {len} entries; at most {MAX_LIST}"));
    }
    Ok(())
}

/// Whether `id` is a valid tool id.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_NAME_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// The namespaced name of a provided method, `tool.<id>.<name>` (ADR-1554): the namespace no
/// engine method uses, so a provided method never shadows one. It is called through
/// `editor.tool_call { tool, method }`, never as a top-level method.
pub fn qualified_name(tool: &str, name: &str) -> String {
    format!("tool.{tool}.{name}")
}

/// Whether `name` is a valid provided-method name.
#[must_use]
pub fn valid_method_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

fn valid_pattern(pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let body = pattern.strip_suffix('*').unwrap_or(pattern);
    !body.is_empty()
        && body.len() <= MAX_NAME_BYTES
        && body
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

/// Where a manifest was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestSource {
    /// `<project>/.regia/tools/`: `autostart` is ignored.
    Project,
    /// `<user dir>/tools/`.
    User,
    /// An enabled out-of-process add-on's `[[editor_tool]]` file, behind project and user folders.
    Addon,
    /// A directory of `REGIA_TOOL_PATH`.
    ToolPath,
}

impl ManifestSource {
    /// `project`, `user`, `addon` or `tool_path`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Addon => "addon",
            Self::ToolPath => "tool_path",
        }
    }
}

/// Inclusive `[engine]` window of a packaged add-on.
///
/// Present even when both bounds are absent: a packaged tool ignores `[requires]` and uses this
/// window instead. `None` on [`DiscoveredTool::package_engine`] means a plain folder manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEngine {
    /// Inclusive lower bound. `None` means no lower bound.
    pub min: Option<semver::Version>,
    /// Inclusive upper bound. `None` means no upper bound.
    pub max: Option<semver::Version>,
}

/// One editor-tool file contributed by an enabled add-on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagedToolFile {
    /// The `<id>.tool.toml` path.
    pub path: PathBuf,
    /// The package `[engine]` window that governs launch.
    pub package_engine: PackageEngine,
}

/// One manifest file found by [`discover`]: the manifest, or why it was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTool {
    /// The file.
    pub path: PathBuf,
    /// Which directory it came from.
    pub source: ManifestSource,
    /// The manifest, or the error.
    pub manifest: Result<ToolManifest, String>,
    /// Set for a packaged add-on. `None` for a project, user or `REGIA_TOOL_PATH` file.
    pub package_engine: Option<PackageEngine>,
}

impl DiscoveredTool {
    /// The manifest's directory (relative `program` and `cwd` resolve against it).
    #[must_use]
    pub fn dir(&self) -> PathBuf {
        self.path.parent().map_or_else(PathBuf::new, Path::to_path_buf)
    }

    /// The tool id: the manifest's, or the file name's for a refused manifest.
    #[must_use]
    pub fn id(&self) -> String {
        match &self.manifest {
            Ok(manifest) => manifest.id.clone(),
            Err(_) => self
                .path
                .file_name()
                .and_then(|f| f.to_str())
                .map(|f| f.strip_suffix(MANIFEST_SUFFIX).unwrap_or(f).to_string())
                .unwrap_or_default(),
        }
    }

    /// Whether the manifest asks to start with the editor and may (outside the project).
    #[must_use]
    pub fn autostarts(&self) -> bool {
        self.source != ManifestSource::Project && self.manifest.as_ref().is_ok_and(|m| m.launch.autostart)
    }
}

/// The directories searched, in order: the project's, the user's, then `REGIA_TOOL_PATH`.
#[must_use]
pub fn discovery_dirs(project: Option<&Path>) -> Vec<(PathBuf, ManifestSource)> {
    let mut dirs = Vec::new();
    if let Some(project) = project {
        dirs.push((
            regia_core::brand::project_state_dir(project).join("tools"),
            ManifestSource::Project,
        ));
    }
    if let Some(user) = regia_platform::paths::user_dir() {
        dirs.push((user.join("tools"), ManifestSource::User));
    }
    if let Some(paths) = std::env::var_os(TOOL_PATH_ENV) {
        dirs.extend(
            std::env::split_paths(&paths)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| (p, ManifestSource::ToolPath)),
        );
    }
    dirs
}

/// Reads every `*.tool.toml` in `dirs` (each directory sorted by file name). A later manifest
/// with an id already seen is refused as a duplicate. Missing directories are skipped.
#[must_use]
pub fn discover(dirs: &[(PathBuf, ManifestSource)]) -> Vec<DiscoveredTool> {
    discover_with_packaged(dirs, &[])
}

/// [`discover`], inserting `packaged` files before the first [`ManifestSource::ToolPath`]
/// directory (or at the end when there is none). Project and user folders therefore stay ahead
/// of an add-on, and an add-on stays ahead of `REGIA_TOOL_PATH`.
#[must_use]
pub fn discover_with_packaged(
    dirs: &[(PathBuf, ManifestSource)],
    packaged: &[PackagedToolFile],
) -> Vec<DiscoveredTool> {
    let mut found: Vec<DiscoveredTool> = Vec::new();
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut inserted = false;
    for (dir, source) in dirs {
        if *source == ManifestSource::ToolPath && !inserted {
            push_packaged(&mut found, &mut seen, packaged);
            inserted = true;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .is_some_and(|f| f.ends_with(MANIFEST_SUFFIX))
            })
            .collect();
        paths.sort();
        for path in paths {
            consider(&mut found, &mut seen, path, *source, None);
        }
    }
    if !inserted {
        push_packaged(&mut found, &mut seen, packaged);
    }
    found
}

fn push_packaged(
    found: &mut Vec<DiscoveredTool>,
    seen: &mut BTreeMap<String, PathBuf>,
    packaged: &[PackagedToolFile],
) {
    let mut files = packaged.to_vec();
    files.sort_by_key(|file| file.path.clone());
    for file in files {
        consider(
            found,
            seen,
            file.path,
            ManifestSource::Addon,
            Some(file.package_engine),
        );
    }
}

fn consider(
    found: &mut Vec<DiscoveredTool>,
    seen: &mut BTreeMap<String, PathBuf>,
    path: PathBuf,
    source: ManifestSource,
    package_engine: Option<PackageEngine>,
) {
    let mut manifest = ToolManifest::load(&path);
    if let Ok(parsed) = &manifest
        && let Some(first) = seen.get(&parsed.id)
    {
        manifest = Err(format!(
            "duplicate tool id `{}`: {} is used",
            parsed.id,
            first.display()
        ));
    }
    if let Ok(parsed) = &manifest {
        seen.insert(parsed.id.clone(), path.clone());
    }
    found.push(DiscoveredTool {
        path,
        source,
        manifest,
        package_engine,
    });
}

/// The editor version tools are checked against (this crate's package version).
#[must_use]
pub fn editor_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| semver::Version::new(0, 0, 0))
}

/// Why `tool` cannot launch on `editor`, or `None` when it can.
///
/// A packaged add-on uses its [`PackageEngine`] window and ignores `[requires]`. A folder
/// manifest uses `[requires].regia`. An invalid manifest returns `None` (its parse error is
/// already the reason it cannot launch).
#[must_use]
pub fn version_refusal(tool: &DiscoveredTool, editor: &semver::Version) -> Option<String> {
    let manifest = tool.manifest.as_ref().ok()?;
    if let Some(window) = &tool.package_engine {
        if let Some(min) = &window.min
            && editor < min
        {
            return Some(format!(
                "editor {editor} is older than this add-on requires ({min})"
            ));
        }
        if let Some(max) = &window.max
            && editor > max
        {
            return Some(format!(
                "editor {editor} is newer than this add-on allows ({max})"
            ));
        }
        return None;
    }
    let range = manifest.requires.regia.as_deref()?;
    let trimmed = range.trim();
    match semver::VersionReq::parse(trimmed) {
        Ok(req) if req.matches(editor) => None,
        Ok(_) | Err(_) => Some(format!("editor {editor} is outside the range `{trimmed}`")),
    }
}

/// Editor-tool files of enabled add-ons for `project` and `user_dir`.
///
/// Scans `<project>/extensions`, each project `extension_paths` entry, and
/// `<user_dir>/extensions`. An add-on contributes when it is enabled or `auto_enable`, and not
/// disabled. With no project, only user add-ons that set `auto_enable` contribute. An
/// engine-incompatible package still contributes; launch refuses its window.
#[must_use]
pub fn packaged_editor_tools(project: Option<&Path>, user_dir: Option<&Path>) -> Vec<PackagedToolFile> {
    use regia_framework::extension::discover;
    use regia_framework::extension::project::ExtensionsConfig;
    use regia_framework::extension::registry::host_platform;

    let config = project
        .and_then(|root| {
            let text = std::fs::read_to_string(root.join("Regia.toml")).ok()?;
            ExtensionsConfig::from_project_toml(&text).ok()
        })
        .unwrap_or_default();
    let (enabled, disabled) = config.effective_lists(host_platform());
    let mut roots = Vec::new();
    if let Some(root) = project {
        roots.push(root.join("extensions"));
        roots.extend(config.extension_paths.iter().map(|extra| root.join(extra)));
    }
    if let Some(user_dir) = user_dir {
        roots.push(user_dir.join("extensions"));
    }
    let found = discover::discover(&roots);
    let mut files = Vec::new();
    for item in found.manifests {
        let id = &item.manifest.id;
        let selected = (enabled.iter().any(|name| name == id) || item.manifest.auto_enable)
            && !disabled.iter().any(|name| name == id);
        if !selected {
            continue;
        }
        let package_engine = PackageEngine {
            min: item.manifest.engine_min.clone(),
            max: item.manifest.engine_max.clone(),
        };
        let ext_dir = PathBuf::from(&item.path);
        for relative in &item.manifest.editor_tools {
            files.push(PackagedToolFile {
                path: ext_dir.join(relative),
                package_engine: package_engine.clone(),
            });
        }
    }
    files
}

/// The program to run: absolute as given, relative to `manifest_dir` when it has a path
/// separator, otherwise a bare name for `PATH` lookup.
#[must_use]
pub fn resolve_program(manifest_dir: &Path, program: &str) -> PathBuf {
    let path = Path::new(program);
    if path.is_absolute() || path.components().count() <= 1 {
        path.to_path_buf()
    } else {
        manifest_dir.join(path)
    }
}

/// The working directory: `cwd` relative to `manifest_dir` (absolute as given), default
/// `manifest_dir`.
#[must_use]
pub fn resolve_cwd(manifest_dir: &Path, cwd: Option<&str>) -> PathBuf {
    match cwd {
        Some(cwd) if Path::new(cwd).is_absolute() => PathBuf::from(cwd),
        Some(cwd) => manifest_dir.join(cwd),
        None => manifest_dir.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED_ROUGE: &str = r#"
format = 1
id = "red-rouge"
name = "Red-Rouge"
version = "0.4.0"
description = "Pick page, review queue and publish calendar."

[launch]
program = "uv"
args = ["run", "red-rouge", "editor-tool"]
autostart = true
env = { RED_ROUGE_PANEL = "1" }

[scope]
permissions = ["read", "play"]
methods = ["replay.*", "camera.*", "render.out_*", "scene.query_entities"]

[[provides]]
name = "pick.list"
description = "The pick page's scenes, newest first."

[[provides]]
name = "queue.approve"
permission = "edit_scene"
params = [{ name = "scene", kind = "string", required = true, description = "Scene id." }]

[panel]
title = "Red-Rouge"
url = "http://127.0.0.1:8765/?panel=1"
"#;

    #[test]
    fn a_full_manifest_parses() {
        let manifest = ToolManifest::parse(RED_ROUGE).expect("valid");
        assert_eq!(manifest.id, "red-rouge");
        assert_eq!(manifest.title(), "Red-Rouge");
        assert_eq!(manifest.launch.args, ["run", "red-rouge", "editor-tool"]);
        assert_eq!(manifest.scope_permissions(), [Permission::Read, Permission::Play]);
        let pick = manifest.provided("pick.list").expect("declared");
        assert_eq!(pick.permission(), Permission::Read, "read is the default");
        let approve = manifest.provided("queue.approve").expect("declared");
        assert_eq!(approve.permission(), Permission::EditScene);
        assert_eq!(approve.params[0].kind, "string");
        assert!(approve.params[0].required);
        let row = approve.to_json("red-rouge");
        assert_eq!(row["tool"], "red-rouge");
        assert_eq!(row["qualified"], "tool.red-rouge.queue.approve");
        assert_eq!(row["params"][0]["name"], "scene");
    }

    #[test]
    fn no_engine_method_is_in_the_tool_namespace() {
        // Provided methods are named `tool.<id>.<name>` and reached only through
        // `editor.tool_call`: no engine or editor method may use that prefix (design constraint 10).
        for method in regia_agent::schema::METHODS {
            assert!(
                !method.name.starts_with("tool."),
                "{} is in the tool namespace",
                method.name
            );
        }
        for (method, _) in crate::tools::agent::methods() {
            assert!(!method.name.starts_with("tool."), "{}", method.name);
        }
        assert!(qualified_name("t", "a.b").starts_with("tool.t."));
    }

    #[test]
    fn a_minimal_manifest_takes_defaults() {
        let manifest = ToolManifest::parse("format = 1\nid = \"tincal\"\n[launch]\nprogram = \"tincal\"\n")
            .expect("valid");
        assert_eq!(manifest.name, "tincal", "name defaults to the id");
        assert_eq!(manifest.title(), "tincal");
        assert!(manifest.scope.permissions.is_empty());
        assert!(manifest.provides.is_empty());
        assert!(!manifest.launch.autostart);
    }

    /// Format 2 reads the crash-containment keys; format 1 without them reads as before and
    /// gets the defaults.
    #[test]
    fn format_two_reads_restart_heartbeat_and_limits() {
        let manifest = ToolManifest::parse(
            "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nrestart = \"on-crash\"\nheartbeat_secs = 30\n\
             limits = { memory_mb = 512, cpu_secs = 600 }\n",
        )
        .expect("format 2");
        assert_eq!(manifest.format, 2);
        assert_eq!(manifest.launch.restart, RestartPolicy::OnCrash);
        assert_eq!(manifest.launch.heartbeat_secs, Some(30));
        assert_eq!(
            manifest.launch.limits,
            ToolLimits {
                memory_mb: Some(512),
                cpu_secs: Some(600)
            }
        );
        let old =
            ToolManifest::parse("format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n").expect("format 1");
        assert_eq!(old.format, 1);
        assert_eq!(old.launch.restart, RestartPolicy::Never);
        assert_eq!(old.launch.heartbeat_secs, None);
        assert!(!old.launch.limits.any());
        assert_eq!(RestartPolicy::OnCrash.name(), "on-crash");
    }

    /// Each refusal names what is wrong; nothing is guessed.
    #[test]
    fn invalid_manifests_say_why() {
        let base = |extra: &str| format!("format = 1\nid = \"t\"\n{extra}\n[launch]\nprogram = \"p\"\n");
        let cases: Vec<(String, &str)> = vec![
            ("id = \"x\"\n[launch]\nprogram = \"p\"\n".into(), "`format = 2` is missing"),
            ("format = 3\nid = \"x\"\n[launch]\nprogram = \"p\"\nnew_key = 1\n".into(), "newer than this editor"),
            (
                "format = 2\nid = \"x\"\n[launch]\nprogram = \"p\"\nnew_key = 1\n".into(),
                "invalid manifest",
            ),
            (
                "format = 1\nid = \"x\"\n[requires]\nregia = \">=0.9.4\"\n[launch]\nprogram = \"p\"\n".into(),
                "format-2 key `requires`",
            ),
            (
                "format = 2\nid = \"x\"\n[requires]\nregia = \"not a range\"\n[launch]\nprogram = \"p\"\n".into(),
                "not a semver range",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\nenv = { REGIA_EDITOR_VERSION = \"x\" }\n".into(),
                "the launcher sets it",
            ),
            ("format = 0\nid = \"x\"\n[launch]\nprogram = \"p\"\n".into(), "not a manifest format"),
            ("format = 1\nid = \"Bad Id\"\n[launch]\nprogram = \"p\"\n".into(), "`id`"),
            ("format = 1\nid = \"t\"\n[launch]\nprogram = \" \"\n".into(), "`launch.program` is empty"),
            (base("typo = 1"), "invalid manifest"),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[scope]\npermissions = [\"tools\"]\n".into(),
                "may not grant \"tools\"",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[scope]\npermissions = [\"root\"]\n".into(),
                "unknown permission",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[scope]\nmethods = [\"*scene\"]\n".into(),
                "pattern",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\nenv = { REGIA_TOOL_TOKEN = \"x\" }\n".into(),
                "the launcher sets it",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\nenv = { REGIA_PROJECT_DIR = \"x\" }\n".into(),
                "the launcher sets it",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[[provides]]\nname = \"a\"\n[[provides]]\nname = \"a\"\n".into(),
                "twice",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[[provides]]\nname = \".a\"\n".into(),
                "`provides` name",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[[provides]]\nname = \"a\"\npermission = \"tools\"\n".into(),
                "must be read, edit_scene, play or assets",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[[provides]]\nname = \"a\"\nparams = [{ name = \"x\", kind = \"int\" }]\n".into(),
                "kind",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\n[panel]\nurl = \"file:///etc/passwd\"\n".into(),
                "http:// or https://",
            ),
            ("not toml at all [".into(), "TOML parse error"),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\nrestart = \"on-crash\"\n".into(),
                "unknown field `restart` in [launch] for format 1; it needs `format = 2`",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\nheartbeat_secs = 30\n".into(),
                "it needs `format = 2`",
            ),
            (
                "format = 1\nid = \"t\"\n[launch]\nprogram = \"p\"\nlimits = { memory_mb = 64 }\n".into(),
                "it needs `format = 2`",
            ),
            (
                "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nrestart = \"always\"\n".into(),
                "invalid manifest",
            ),
            (
                "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nheartbeat_secs = 1\n".into(),
                "`launch.heartbeat_secs` is 1; it must be 5-3600",
            ),
            (
                "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nlimits = { memory_mb = 1 }\n".into(),
                "`launch.limits.memory_mb` is 1",
            ),
            (
                "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nlimits = { cpu_secs = 0 }\n".into(),
                "`launch.limits.cpu_secs` is 0",
            ),
            (
                "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nlimits = { disk_mb = 1 }\n".into(),
                "invalid manifest",
            ),
            (
                "format = 2\nid = \"t\"\n[launch]\nprogram = \"p\"\nnew_key = 1\n".into(),
                "invalid manifest",
            ),
        ];
        for (text, needle) in cases {
            let error = ToolManifest::parse(&text).expect_err(&text);
            assert!(error.contains(needle), "{text:?}: {error}");
        }
    }

    #[test]
    fn names_and_patterns() {
        assert!(valid_id("red-rouge"));
        assert!(valid_id("tincal_2"));
        assert!(!valid_id(""));
        assert!(!valid_id("Red"));
        assert!(!valid_id(&"a".repeat(MAX_NAME_BYTES + 1)));
        assert!(valid_method_name("pick.list"));
        assert!(!valid_method_name("pick."));
        assert!(!valid_method_name("Pick"));
        assert!(valid_pattern("*"));
        assert!(valid_pattern("scene.*"));
        assert!(valid_pattern("render.out_*"));
        assert!(!valid_pattern("**"));
        assert!(!valid_pattern("a*b"));
    }

    #[test]
    fn programs_and_working_dirs_resolve_against_the_manifest() {
        let dir = Path::new("tools-dir");
        assert_eq!(resolve_program(dir, "uv"), PathBuf::from("uv"), "PATH lookup");
        assert_eq!(resolve_program(dir, "bin/tool"), dir.join("bin/tool"));
        let absolute = std::env::temp_dir().join("tool");
        assert_eq!(resolve_program(dir, &absolute.to_string_lossy()), absolute);
        assert_eq!(resolve_cwd(dir, None), dir);
        assert_eq!(resolve_cwd(dir, Some("work")), dir.join("work"));
    }

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).expect("write manifest");
    }

    /// Discovery reads the project's, then later directories; the first id wins, bad files and
    /// misnamed files are listed with their errors, and only non-project manifests autostart.
    #[test]
    fn discovery_orders_reports_and_deduplicates() {
        let root = regia_test_utils::unique_temp_dir("tool-manifests");
        let project = root.join("project");
        let user = root.join("user");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::create_dir_all(&user).expect("user dir");
        write(&project.join("red-rouge.tool.toml"), RED_ROUGE);
        write(&project.join("broken.tool.toml"), "format = 1\n");
        write(&project.join("ignored.txt"), "not a manifest");
        write(&user.join("red-rouge.tool.toml"), RED_ROUGE);
        write(
            &user.join("misnamed.tool.toml"),
            "format = 1\nid = \"other\"\n[launch]\nprogram = \"p\"\n",
        );
        write(
            &user.join("tincal.tool.toml"),
            "format = 1\nid = \"tincal\"\n[launch]\nprogram = \"tincal\"\nautostart = true\n",
        );
        let dirs = vec![
            (project.clone(), ManifestSource::Project),
            (user.clone(), ManifestSource::User),
            (root.join("missing"), ManifestSource::ToolPath),
        ];
        let found = discover(&dirs);
        let summary: Vec<(String, ManifestSource, bool)> = found
            .iter()
            .map(|tool| (tool.id(), tool.source, tool.manifest.is_ok()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("broken".to_string(), ManifestSource::Project, false),
                ("red-rouge".to_string(), ManifestSource::Project, true),
                ("misnamed".to_string(), ManifestSource::User, false),
                ("red-rouge".to_string(), ManifestSource::User, false),
                ("tincal".to_string(), ManifestSource::User, true),
            ]
        );
        assert!(
            found[2]
                .manifest
                .as_ref()
                .expect_err("misnamed")
                .contains("must be named other.tool.toml")
        );
        assert!(
            found[3]
                .manifest
                .as_ref()
                .expect_err("duplicate")
                .contains("duplicate tool id")
        );
        assert!(!found[1].autostarts(), "a project manifest never autostarts");
        assert!(found[4].autostarts());
        assert_eq!(found[1].dir(), project);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn format_2_requires_parses_and_format_1_without_it_stays_readable() {
        let ranged = ToolManifest::parse(
            "format = 2\nid = \"wide\"\n[launch]\nprogram = \"p\"\n[requires]\nregia = \">=0.9.4, <0.10\"\n",
        )
        .expect("format 2");
        assert_eq!(ranged.requires.regia.as_deref(), Some(">=0.9.4, <0.10"));
        let plain = ToolManifest::parse("format = 2\nid = \"plain\"\n[launch]\nprogram = \"p\"\n")
            .expect("no requires");
        assert!(plain.requires.regia.is_none());
        let format_1 = ToolManifest::parse(RED_ROUGE).expect("format 1");
        assert!(format_1.requires.regia.is_none());
    }

    fn tool_text(id: &str, program: &str) -> String {
        format!("format = 1\nid = \"{id}\"\n[launch]\nprogram = \"{program}\"\n")
    }

    /// A project or user file wins over a packaged copy of the same id. A packaged file wins
    /// over `REGIA_TOOL_PATH`. The packaged copy is still listed, as a duplicate.
    #[test]
    fn packaged_tools_sit_behind_project_and_user_folders() {
        let root = regia_test_utils::unique_temp_dir("tool-override");
        let project = root.join("project");
        let user = root.join("user");
        let extra = root.join("path");
        let addon = root.join("addon");
        for dir in [&project, &user, &extra, &addon] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        write(&project.join("red.tool.toml"), &tool_text("red", "project"));
        write(&user.join("red.tool.toml"), &tool_text("red", "user"));
        write(&user.join("onlyuser.tool.toml"), &tool_text("onlyuser", "user"));
        write(&extra.join("extra.tool.toml"), &tool_text("extra", "path"));
        write(&extra.join("onlypath.tool.toml"), &tool_text("onlypath", "path"));
        write(&addon.join("red.tool.toml"), &tool_text("red", "addon"));
        write(&addon.join("extra.tool.toml"), &tool_text("extra", "addon"));
        let window = PackageEngine {
            min: Some(semver::Version::new(0, 9, 4)),
            max: Some(semver::Version::new(0, 9, 9)),
        };
        let packaged = vec![
            PackagedToolFile {
                path: addon.join("red.tool.toml"),
                package_engine: window.clone(),
            },
            PackagedToolFile {
                path: addon.join("extra.tool.toml"),
                package_engine: window,
            },
        ];
        let dirs = vec![
            (project, ManifestSource::Project),
            (user, ManifestSource::User),
            (extra, ManifestSource::ToolPath),
        ];
        let found = discover_with_packaged(&dirs, &packaged);
        let summary: Vec<(String, ManifestSource, bool, &str)> = found
            .iter()
            .map(|tool| {
                let program = tool
                    .manifest
                    .as_ref()
                    .map(|m| m.launch.program.as_str())
                    .unwrap_or("dup");
                (tool.id(), tool.source, tool.manifest.is_ok(), program)
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("red".into(), ManifestSource::Project, true, "project"),
                ("onlyuser".into(), ManifestSource::User, true, "user"),
                ("red".into(), ManifestSource::User, false, "dup"),
                ("extra".into(), ManifestSource::Addon, true, "addon"),
                ("red".into(), ManifestSource::Addon, false, "dup"),
                ("extra".into(), ManifestSource::ToolPath, false, "dup"),
                ("onlypath".into(), ManifestSource::ToolPath, true, "path"),
            ]
        );
        assert!(
            found[3].package_engine.is_some(),
            "the winning packaged tool keeps its window"
        );
        assert!(
            found[4]
                .manifest
                .as_ref()
                .expect_err("dup")
                .contains("duplicate tool id")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn version_refusal_uses_the_range_or_the_package_window() {
        let ranged = ToolManifest::parse(
            "format = 2\nid = \"wide\"\n[launch]\nprogram = \"p\"\n[requires]\nregia = \">=0.9.4, <0.10\"\n",
        )
        .expect("valid");
        let folder = DiscoveredTool {
            path: PathBuf::from("wide.tool.toml"),
            source: ManifestSource::User,
            manifest: Ok(ranged.clone()),
            package_engine: None,
        };
        let inside = semver::Version::new(0, 9, 4);
        let older = semver::Version::new(0, 8, 3);
        let between = semver::Version::new(0, 9, 1);
        let newer = semver::Version::new(0, 10, 0);
        assert!(version_refusal(&folder, &inside).is_none());
        let low = version_refusal(&folder, &older).expect("outside");
        assert!(low.contains("outside the range `>=0.9.4, <0.10`"), "{low}");
        assert!(
            version_refusal(&folder, &newer)
                .expect("outside")
                .contains("outside the range")
        );
        assert!(
            version_refusal(&folder, &between)
                .expect("below the range")
                .contains("outside the range")
        );

        let packaged = DiscoveredTool {
            path: PathBuf::from("wide.tool.toml"),
            source: ManifestSource::Addon,
            manifest: Ok(ranged),
            package_engine: Some(PackageEngine {
                min: Some(semver::Version::new(0, 9, 0)),
                max: Some(semver::Version::new(0, 9, 5)),
            }),
        };
        assert!(
            version_refusal(&packaged, &between).is_none(),
            "0.9.1 is inside the package window and [requires] is ignored"
        );
        let too_old = version_refusal(&packaged, &older).expect("below min");
        assert!(too_old.contains("older than this add-on requires"), "{too_old}");
        let too_new = version_refusal(&packaged, &newer).expect("above max");
        assert!(too_new.contains("newer than this add-on allows"), "{too_new}");
        let open = DiscoveredTool {
            package_engine: Some(PackageEngine { min: None, max: None }),
            ..packaged
        };
        assert!(
            version_refusal(&open, &newer).is_none(),
            "an open package window allows any editor"
        );
    }

    #[test]
    fn discovery_dirs_start_with_the_project() {
        let project = Path::new("some-project");
        let dirs = discovery_dirs(Some(project));
        assert_eq!(dirs[0].1, ManifestSource::Project);
        assert!(dirs[0].0.ends_with("tools"));
        assert!(
            discovery_dirs(None)
                .iter()
                .all(|(_, source)| *source != ManifestSource::Project)
        );
    }
}
