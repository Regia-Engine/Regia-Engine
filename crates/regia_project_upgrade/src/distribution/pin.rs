// SPDX-License-Identifier: MPL-2.0
//! A project's engine pin: the engine dependency lines of its `Cargo.toml` files and the
//! `Regia.toml [project] engine` line (spec 94 § 3.2).
//!
//! The rewrite is line based so a manifest keeps its comments, order and formatting: only the
//! source keys of an engine dependency's one-line inline table change. A dependency written as a
//! `[dependencies.regia_x]` table, or as an inline table over several lines, is refused with
//! `engine_dep_layout` and its line, for the developer to edit by hand.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use regia_agent::manifest_edit::{header_keys, set_table_key};
use regia_core::engine_version::{EngineRequirement, ReleaseLine};

use super::{DistError, EngineSource, is_absolute_text, is_engine_tree, slash_path};

/// The crates the engine's root `Cargo.toml` replaces through `[patch.crates-io]` with its copies in
/// `vendor/<crate>` and that no engine crate names by path (ADR-12561). Cargo applies `[patch]` only
/// from the root manifest of the build, so a game's root carries these too (the `regia new` templates
/// do); [`rewrite_pin`] repoints them with the engine dependencies. Each copy is the directory
/// `vendor/<crate>` named after its crate, so one path rule serves every entry. Sorted by name.
pub const ENGINE_PATCHES: &[&str] = &["egui", "egui-wgpu", "naga", "wgpu-hal", "winit"];

/// The keys of a dependency that name where it comes from; a rewrite replaces exactly these.
const SOURCE_KEYS: &[&str] = &["path", "git", "tag", "branch", "rev", "version", "registry"];

/// Where one engine dependency line points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DepSource {
    /// `path = "…"`, as written (relative to the manifest's directory unless absolute).
    Path(String),
    /// `git = "…"` with its `tag`, `branch` or `rev` (empty when none is given).
    Git {
        /// Repository URL.
        url: String,
        /// The `tag`, `branch` or `rev` value.
        reference: String,
    },
    /// `version = "…"` from a registry (`None` = the default registry).
    Registry {
        /// The `registry` key.
        registry: Option<String>,
        /// The version requirement as written.
        version: String,
    },
    /// `workspace = true`: the source is the workspace table's line (also a site when the
    /// workspace manifest is in the project).
    Workspace,
}

/// One engine dependency line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepSite {
    /// The manifest, relative to the project root, with `/` separators.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// The dependency key (`regia`, `regia_dylib`, …).
    pub krate: String,
    /// Where it points.
    pub source: DepSource,
}

impl DepSite {
    /// The engine source this line names, in `EngineSource` text form (`path:` + the engine root
    /// relative to the project when it is inside it), or `None` for a workspace reference.
    pub fn engine_source_text(&self, project: &Path) -> Option<String> {
        match &self.source {
            DepSource::Path(path) => {
                let root = strip_crate_suffix(path, &self.krate);
                if is_absolute_text(&root) {
                    return Some(format!("path:{root}"));
                }
                let manifest_dir = Path::new(&self.file).parent().unwrap_or(Path::new(""));
                let joined = normalize(&manifest_dir.join(&root));
                if joined.starts_with("..") {
                    // Outside the project: show it absolute.
                    let abs = normalize(&project.join(&joined));
                    Some(format!("path:{}", slash_path(&abs)))
                } else {
                    Some(format!("path:{}", slash_path(&joined)))
                }
            }
            DepSource::Git { url, reference } => Some(format!("git:{url}#{reference}")),
            DepSource::Registry { registry, version } => Some(format!(
                "registry:{}@{}",
                registry.as_deref().unwrap_or("crates-io"),
                version.trim_start_matches('=')
            )),
            DepSource::Workspace => None,
        }
    }
}

/// Every engine dependency line of a project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnginePin {
    /// The lines, by file then line.
    pub sites: Vec<DepSite>,
}

impl EnginePin {
    /// The distinct engine sources the sites name, sorted (more than one is `engine_sources_mixed`).
    pub fn sources(&self, project: &Path) -> Vec<String> {
        let mut out: Vec<String> = self
            .sites
            .iter()
            .filter_map(|site| site.engine_source_text(project))
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// The new text of one manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinEdit {
    /// The manifest, relative to the project root, with `/` separators.
    pub file: String,
    /// Its full new text.
    pub text: String,
    /// How many dependency lines changed.
    pub changed_lines: usize,
}

/// `path` without a trailing `/crates/<krate>` (the engine root of a path dependency).
fn strip_crate_suffix(path: &str, krate: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_end_matches('/');
    let suffix = format!("/crates/{krate}");
    match path.strip_suffix(&suffix) {
        Some(root) if !root.is_empty() => root.to_string(),
        Some(_) => "/".to_string(),
        None if path == format!("crates/{krate}") => ".".to_string(),
        None => path.to_string(),
    }
}

/// Lexically removes `.` and resolves `..` against earlier components (leading `..` are kept).
fn normalize(path: &Path) -> PathBuf {
    let mut out: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(component),
            },
            other => out.push(other),
        }
    }
    if out.is_empty() {
        PathBuf::from(".")
    } else {
        out.iter().collect()
    }
}

/// True for `regia` and `regia_*` dependency keys (the engine crates), unless the project defines
/// that package itself (`own`): a game may be called `regia_arena`, and its launcher depends on it.
fn is_engine_crate(key: &str, own: &BTreeSet<String>) -> bool {
    (key == "regia" || key.starts_with("regia_")) && !own.contains(key)
}

/// The packages the project's own manifests define.
fn own_packages(project: &Path, manifests: &[String]) -> BTreeSet<String> {
    let name = |file: &String| {
        let text = regia_core::regular_file::read_to_string(project.join(file)).ok()?;
        let table: toml::Table = toml::from_str(&text).ok()?;
        Some(table.get("package")?.get("name")?.as_str()?.to_string())
    };
    manifests.iter().filter_map(name).collect()
}

/// The section a `[header]` opens, as far as engine dependencies care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// A `*dependencies` table.
    Deps,
    /// A `[patch.<registry>]` table.
    Patch,
    /// Any other table.
    Other,
}

fn is_deps_key(key: &str) -> bool {
    matches!(key, "dependencies" | "dev-dependencies" | "build-dependencies")
}

/// Reads a header line (`[a.b]` or `[[a]]`). `Ok(None)` for a non-header line; `Err` for a
/// `[dependencies.regia_x]` table (an engine dependency in a layout the rewrite does not edit).
fn parse_header(trimmed: &str, own: &BTreeSet<String>) -> Result<Option<Section>, String> {
    if !trimmed.starts_with('[') {
        return Ok(None);
    }
    let inner = trimmed.trim_start_matches('[');
    let Some(end) = inner.find(']') else {
        return Ok(Some(Section::Other));
    };
    let keys = header_keys(&inner[..end]);
    if keys.len() == 2 && keys[0] == "patch" && !trimmed.starts_with("[[") {
        return Ok(Some(Section::Patch));
    }
    if keys.last().is_some_and(|k| is_deps_key(k)) {
        return Ok(Some(Section::Deps));
    }
    if keys.len() >= 2
        && is_deps_key(&keys[keys.len() - 2])
        && keys.last().is_some_and(|k| is_engine_crate(k, own))
    {
        return Err(keys.last().cloned().unwrap_or_default());
    }
    Ok(Some(Section::Other))
}

/// Splits `text` at top-level occurrences of `sep` (outside strings, arrays and inline tables).
/// Stops at a `#` comment outside a string; returns the parts and the byte offset where the
/// comment starts (or `text.len()`).
fn split_top(text: &str, sep: char) -> (Vec<&str>, usize) {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0usize;
    for (i, c) in text.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' && q == '"' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '[' | '{' => depth += 1,
            ']' | '}' => depth -= 1,
            '#' => {
                parts.push(&text[start..i]);
                return (parts, i);
            }
            c if c == sep && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    (parts, text.len())
}

/// The unquoted key of `key = value` text.
fn unquote_key(key: &str) -> String {
    key.trim().trim_matches(|c| c == '"' || c == '\'').to_string()
}

/// A parsed engine dependency line.
struct DepLine {
    /// Everything up to and including the `=` (kept verbatim).
    head: String,
    /// The key, unquoted.
    krate: String,
    /// The inline table's entries other than the source keys, verbatim and in order (`None` for a
    /// plain version string).
    kept: Vec<String>,
    /// The source the line names.
    source: DepSource,
    /// The key a git source's reference came from (`tag`, `branch` or `rev`; empty otherwise).
    reference_key: &'static str,
    /// A trailing comment (with its leading whitespace), kept verbatim.
    comment: String,
}

/// The string value of `key = "value"` entry text, or `None`.
fn string_value(value: &str) -> Option<String> {
    let parsed: toml::Table = toml::from_str(&format!("v = {}", value.trim())).ok()?;
    parsed.get("v")?.as_str().map(str::to_string)
}

/// Parses one line of a dependencies table. `Ok(None)`: not an engine dependency. `Err`: an engine
/// dependency whose layout the rewrite does not edit (`why`).
fn parse_dep_line(line: &str, own: &BTreeSet<String>) -> Result<Option<DepLine>, String> {
    parse_source_line(line, &|key| is_engine_crate(key, own))
}

/// Parses one `key = { … }` line whose key `wanted` accepts. `Ok(None)`: another key or no entry.
/// `Err`: a wanted key in a layout the rewrite does not edit (`why`).
fn parse_source_line(line: &str, wanted: &dyn Fn(&str) -> bool) -> Result<Option<DepLine>, String> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    let (parts, comment_at) = split_top(line, '=');
    if parts.len() < 2 {
        return Ok(None);
    }
    let key_text = parts[0];
    let key = unquote_key(key_text);
    // A dotted key (`regia.workspace = true`, `regia.path = "…"`).
    let (key, dotted) = match key.split_once('.') {
        Some((first, rest)) => (unquote_key(first), Some(rest.trim().to_string())),
        None => (key.clone(), None),
    };
    if !wanted(&key) {
        return Ok(None);
    }
    let eq = key_text.len();
    let value = line[eq + 1..comment_at].trim();
    let comment = line[comment_at..].to_string();
    let comment = if comment.is_empty() {
        String::new()
    } else {
        // Keep the spacing before the `#`.
        let before = &line[eq + 1..comment_at];
        let pad = &before[before.trim_end().len()..];
        format!("{pad}{comment}")
    };
    if let Some(dotted) = dotted {
        return if dotted == "workspace" {
            Ok(Some(DepLine {
                head: line[..=eq].to_string(),
                krate: key,
                kept: Vec::new(),
                source: DepSource::Workspace,
                reference_key: "",
                comment,
            }))
        } else {
            Err(format!("`{key}` uses dotted keys"))
        };
    }
    let head = line[..=eq].to_string();
    if let Some(version) = string_value(value) {
        return Ok(Some(DepLine {
            head,
            krate: key,
            kept: Vec::new(),
            source: DepSource::Registry {
                registry: None,
                version,
            },
            reference_key: "",
            comment,
        }));
    }
    if !value.starts_with('{') || !value.ends_with('}') {
        return Err(format!("`{key}` is not a one-line inline table"));
    }
    let body = &value[1..value.len() - 1];
    let (entries, _) = split_top(body, ',');
    let mut kept = Vec::new();
    let mut found: Vec<(String, String)> = Vec::new();
    let mut workspace = false;
    for entry in entries {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((k, v)) = entry.split_once('=') else {
            return Err(format!("`{key}` has an entry without `=`"));
        };
        let k = unquote_key(k);
        if k == "workspace" {
            workspace = true;
            kept.push(entry.to_string());
        } else if SOURCE_KEYS.contains(&k.as_str()) {
            let Some(v) = string_value(v) else {
                return Err(format!("`{key}.{k}` is not a string"));
            };
            found.push((k, v));
        } else {
            kept.push(entry.to_string());
        }
    }
    let get = |name: &str| found.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let mut reference_key = "";
    let source = if workspace {
        DepSource::Workspace
    } else if let Some(path) = get("path") {
        DepSource::Path(path)
    } else if let Some(url) = get("git") {
        let reference = ["tag", "branch", "rev"]
            .into_iter()
            .find_map(|key| get(key).map(|value| (key, value)));
        let reference = match reference {
            Some((key, value)) => {
                reference_key = key;
                value
            }
            None => String::new(),
        };
        DepSource::Git { url, reference }
    } else if let Some(version) = get("version") {
        DepSource::Registry {
            registry: get("registry"),
            version,
        }
    } else {
        return Err(format!("`{key}` names no source"));
    };
    Ok(Some(DepLine {
        head,
        krate: key,
        kept,
        source,
        reference_key,
        comment,
    }))
}

/// The engine dependency lines of one manifest's text: `(line number, parsed line)`.
fn dep_lines(file: &str, text: &str, own: &BTreeSet<String>) -> Result<Vec<(usize, DepLine)>, DistError> {
    let layout = |line: usize, why: String| {
        DistError::new(
            "engine_dep_layout",
            format!(
                "{file}:{line}: {why}; write engine dependencies as one-line inline tables \
                 (`regia = {{ path = \"…\" }}`) or edit this line by hand"
            ),
        )
    };
    let mut section = Section::Other;
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        match parse_header(line.trim(), own) {
            Ok(Some(next)) => {
                section = next;
                continue;
            }
            Ok(None) => {}
            Err(krate) => return Err(layout(number, format!("`{krate}` is a dependency table"))),
        }
        if section != Section::Deps {
            continue;
        }
        match parse_dep_line(line, own) {
            Ok(Some(dep)) => out.push((number, dep)),
            Ok(None) => {}
            Err(why) => return Err(layout(number, why)),
        }
    }
    // A dotted declaration can create a dependency table without any section header.
    // Match each repository site once, including repeated keys in different target tables.
    if let Ok(table) = text.parse::<toml::Table>() {
        let mut editable: Vec<_> = out
            .iter()
            .filter_map(|(_, dep)| match &dep.source {
                DepSource::Git { url, .. } => Some((dep.krate.as_str(), url.as_str())),
                _ => None,
            })
            .collect();
        for (key, url) in repository_sites(&table, own) {
            let Some(index) = editable.iter().position(|site| *site == (key, url)) else {
                return Err(DistError::new(
                    "engine_dep_layout",
                    format!(
                        "{file}: write the repository dependency `{key}` as a one-line inline table under its dependency header"
                    ),
                ));
            };
            editable.swap_remove(index);
        }
    }
    Ok(out)
}

/// Repository dependencies in root, workspace and target tables, independent of their spelling.
fn repository_sites<'a>(table: &'a toml::Table, own: &BTreeSet<String>) -> Vec<(&'a str, &'a str)> {
    let workspace = table.get("workspace").and_then(toml::Value::as_table);
    let targets = table
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(toml::Value::as_table));
    let mut sites = Vec::new();
    for scope in std::iter::once(table).chain(workspace).chain(targets) {
        for (section, entries) in scope {
            if is_deps_key(section)
                && let Some(deps) = entries.as_table()
            {
                for (key, dep) in deps {
                    let package = dep.get("package").and_then(toml::Value::as_str).unwrap_or(key);
                    if is_engine_crate(package, own)
                        && let Some(url) = dep.get("git").and_then(toml::Value::as_str)
                    {
                        sites.push((key.as_str(), url));
                    }
                }
            }
        }
    }
    sites
}

/// The engine patch lines of one manifest's text (`[patch.<registry>]` entries for
/// [`ENGINE_PATCHES`] that point at a `vendor/<crate>` path or at a git repository): `(line number,
/// parsed line)`. A line in a layout the rewrite does not edit is skipped, not refused: patch
/// entries are the game's own table, and a hand-written one stays as written.
fn patch_lines(text: &str, own: &BTreeSet<String>) -> Vec<(usize, DepLine)> {
    let mut section = Section::Other;
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        match parse_header(line.trim(), own) {
            Ok(Some(next)) => {
                section = next;
                continue;
            }
            Ok(None) => {}
            Err(_) => {
                section = Section::Other;
                continue;
            }
        }
        if section != Section::Patch {
            continue;
        }
        let Ok(Some(entry)) = parse_source_line(line, &|key| ENGINE_PATCHES.contains(&key)) else {
            continue;
        };
        let engine_copy = match &entry.source {
            DepSource::Path(path) => {
                let path = path.replace('\\', "/");
                let suffix = format!("vendor/{}", entry.krate);
                path.trim_end_matches('/') == suffix
                    || path.trim_end_matches('/').ends_with(&format!("/{suffix}"))
            }
            DepSource::Git { .. } => true,
            DepSource::Registry { .. } | DepSource::Workspace => false,
        };
        if engine_copy {
            out.push((index + 1, entry));
        }
    }
    out
}

/// Every `Cargo.toml` of the project, relative and sorted, skipping `target/`, `.git*` and engine
/// trees (a vendored release or checkout is never rewritten).
fn manifests(project: &Path) -> Result<Vec<String>, DistError> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(project).into_iter().filter_entry(|entry| {
        let name = entry.file_name().to_string_lossy();
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_type().is_dir() {
            return !name.starts_with(".git") && name != "target" && !is_engine_tree(entry.path());
        }
        true
    });
    for entry in walker {
        let entry =
            entry.map_err(|err| DistError::new("io_error", format!("{}: {err}", project.display())))?;
        if entry.file_type().is_file() && entry.file_name() == "Cargo.toml" {
            let rel = entry.path().strip_prefix(project).unwrap_or(entry.path());
            out.push(slash_path(rel));
        }
    }
    out.sort();
    Ok(out)
}

/// Reads every engine dependency line of the project.
///
/// # Errors
///
/// `engine_dep_layout` for a line the rewrite cannot edit; `io_error` for an unreadable manifest.
pub fn read_pin(project: &Path) -> Result<EnginePin, DistError> {
    let mut sites = Vec::new();
    let files = manifests(project)?;
    let own = own_packages(project, &files);
    for file in files {
        let path = project.join(&file);
        let text =
            regia_core::regular_file::read_to_string(&path).map_err(|err| DistError::io(&path, &err))?;
        for (line, dep) in dep_lines(&file, &text, &own)? {
            sites.push(DepSite {
                file: file.clone(),
                line,
                krate: dep.krate,
                source: dep.source,
            });
        }
    }
    Ok(EnginePin { sites })
}

/// Every engine dependency line of the project that names a source, by file then line, with the key
/// of its git reference (`tag`, `branch` or `rev`; empty for none).
pub(super) fn source_lines(project: &Path) -> Result<Vec<(DepSite, &'static str)>, DistError> {
    let files = manifests(project)?;
    let own = own_packages(project, &files);
    let mut found = Vec::new();
    for file in files {
        let path = project.join(&file);
        let text =
            regia_core::regular_file::read_to_string(&path).map_err(|err| DistError::io(&path, &err))?;
        for (line, dep) in dep_lines(&file, &text, &own)? {
            if dep.source != DepSource::Workspace {
                let site = DepSite {
                    file: file.clone(),
                    line,
                    krate: dep.krate,
                    source: dep.source,
                };
                found.push((site, dep.reference_key));
            }
        }
    }
    Ok(found)
}

/// Whether a manifest of the project takes an engine crate from git, in any TOML layout. For a
/// project whose lines [`read_pin`] refuses, so that they cannot be moved.
pub fn names_git_engine(project: &Path) -> bool {
    fn within(table: &toml::Table, own: &BTreeSet<String>) -> bool {
        table.iter().any(|(key, value)| {
            value.as_table().is_some_and(|inner| {
                (is_engine_crate(key, own) && inner.contains_key("git")) || within(inner, own)
            })
        })
    }
    let Ok(files) = manifests(project) else {
        return false;
    };
    let own = own_packages(project, &files);
    files.iter().any(|file| {
        regia_core::regular_file::read_to_string(project.join(file))
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .is_some_and(|table| within(&table, &own) || !repository_sites(&table, &own).is_empty())
    })
}

/// The source entries for `krate` in a manifest at `file` (project-relative).
fn source_entries(source: &EngineSource, file: &str, krate: &str) -> Vec<String> {
    match source {
        EngineSource::Path(root) => vec![engine_path_entry(root, file, &format!("crates/{krate}"))],
        EngineSource::Git { url, tag } => vec![format!("git = \"{url}\""), format!("tag = \"{tag}\"")],
        EngineSource::Registry { name, version } => vec![
            format!("version = \"={version}\""),
            format!("registry = \"{name}\""),
        ],
    }
}

/// The source entries of the engine patch line for `krate` in a manifest at `file`: the engine's
/// `vendor/<krate>` in the same checkout or repository tag as the engine crates. `None` for a
/// registry source, whose engine has no `vendor/` tree; the line is removed.
fn patch_entries(source: &EngineSource, file: &str, krate: &str) -> Option<Vec<String>> {
    match source {
        EngineSource::Path(root) => Some(vec![engine_path_entry(root, file, &format!("vendor/{krate}"))]),
        EngineSource::Git { url, tag } => Some(vec![format!("git = \"{url}\""), format!("tag = \"{tag}\"")]),
        EngineSource::Registry { .. } => None,
    }
}

/// False when `source` is a path whose engine directory exists without `vendor/<krate>`.
fn has_vendored_copy(project: &Path, source: &EngineSource, krate: &str) -> bool {
    let EngineSource::Path(root) = source else {
        return true;
    };
    let dir = if root.is_absolute() {
        root.clone()
    } else {
        project.join(root)
    };
    !dir.is_dir() || dir.join("vendor").join(krate).join("Cargo.toml").is_file()
}

/// `path = "<engine root>/<sub>"` for a path source, relative to the manifest at `file` when the
/// root is relative (to the project).
fn engine_path_entry(root: &Path, file: &str, sub: &str) -> String {
    let root = slash_path(root);
    let root = root.trim_end_matches('/');
    let path = if is_absolute_text(root) {
        format!("{root}/{sub}")
    } else {
        let depth = Path::new(file).parent().map_or(0, |dir| dir.components().count());
        let up = "../".repeat(depth);
        let rel = root.trim_start_matches("./");
        if rel == "." || rel.is_empty() {
            format!("{up}{sub}")
        } else {
            format!("{up}{rel}/{sub}")
        }
    };
    format!("path = \"{path}\"")
}

/// The new text of every manifest whose engine dependencies `source` changes (workspace
/// references are left alone), with its engine patch lines ([`ENGINE_PATCHES`]) repointed at the
/// same engine's `vendor/<crate>` (removed for a registry source). Line endings are kept; a
/// manifest that would not change is not listed.
///
/// A path source whose engine directory exists but has no `vendor/<crate>` also removes that
/// patch line: Cargo refuses a patch path that does not exist, and the game builds without it.
///
/// # Errors
///
/// As [`read_pin`]; `engine_crate_missing` when a path source has no `crates/<krate>` for a
/// dependency (checked only when the directory exists).
pub fn rewrite_pin(project: &Path, source: &EngineSource) -> Result<Vec<PinEdit>, DistError> {
    if let EngineSource::Path(root) = source {
        let dir = if root.is_absolute() {
            root.clone()
        } else {
            project.join(root)
        };
        if dir.is_dir() {
            for site in read_pin(project)?.sites {
                if site.source != DepSource::Workspace
                    && !dir.join("crates").join(&site.krate).join("Cargo.toml").is_file()
                {
                    return Err(DistError::new(
                        "engine_crate_missing",
                        format!(
                            "{}:{}: `{}` is not in {} (crates/{}/Cargo.toml)",
                            site.file,
                            site.line,
                            site.krate,
                            dir.display(),
                            site.krate
                        ),
                    ));
                }
            }
        }
    }
    let mut edits = Vec::new();
    let files = manifests(project)?;
    let own = own_packages(project, &files);
    for file in files {
        let path = project.join(&file);
        let text =
            regia_core::regular_file::read_to_string(&path).map_err(|err| DistError::io(&path, &err))?;
        let deps = dep_lines(&file, &text, &own)?;
        let patches = patch_lines(&text, &own);
        if deps.is_empty() && patches.is_empty() {
            continue;
        }
        let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
        let mut changed = 0usize;
        for (number, dep) in deps {
            if dep.source == DepSource::Workspace {
                continue;
            }
            let mut entries = source_entries(source, &file, &dep.krate);
            entries.extend(dep.kept.iter().cloned());
            let ending = {
                let original = &lines[number - 1];
                &original[original.trim_end_matches(['\n', '\r']).len()..]
            }
            .to_string();
            let new_line = format!("{} {{ {} }}{}{ending}", dep.head, entries.join(", "), dep.comment);
            if lines[number - 1] != new_line {
                lines[number - 1] = new_line;
                changed += 1;
            }
        }
        for (number, entry) in patches {
            let original = lines[number - 1].clone();
            let ending = &original[original.trim_end_matches(['\n', '\r']).len()..];
            let new_line = match patch_entries(source, &file, &entry.krate) {
                Some(_) if !has_vendored_copy(project, source, &entry.krate) => String::new(),
                Some(mut entries) => {
                    entries.extend(entry.kept.iter().cloned());
                    format!(
                        "{} {{ {} }}{}{ending}",
                        entry.head,
                        entries.join(", "),
                        entry.comment
                    )
                }
                None => String::new(),
            };
            if original != new_line {
                lines[number - 1] = new_line;
                changed += 1;
            }
        }
        if changed > 0 {
            edits.push(PinEdit {
                file,
                text: lines.concat(),
                changed_lines: changed,
            });
        }
    }
    Ok(edits)
}

/// What the project's root `Cargo.toml` needs for the engine's `[patch.crates-io]` lines
/// ([`ENGINE_PATCHES`]); see [`engine_patch_addition`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchAddition {
    /// The root manifest patches every engine crate it can (it may name the game's own copy).
    Current,
    /// Lines to add.
    Add {
        /// The root manifest's full new text.
        text: String,
        /// The crates whose patch line is added, in [`ENGINE_PATCHES`] order.
        crates: Vec<&'static str>,
    },
    /// The engine comes from a registry, which ships no `vendor/` tree: the game builds the upstream
    /// [`ENGINE_PATCHES`] crates.
    Registry,
    /// Nothing to add, and nothing to report beyond `why` (no root manifest, no engine
    /// dependency, mixed sources, or a path engine without `vendor/` copies).
    Skipped(String),
    /// The root manifest needs lines this does not write (`why`): edit it by hand.
    Manual(String),
}

/// Where the added patch lines point, one entry list per crate.
enum PatchFrom {
    /// `(crate, source entries)` for each crate the engine has a copy of.
    Entries(Vec<(&'static str, Vec<String>)>),
    /// A registry engine.
    Registry,
    /// No source to take (`why`).
    Skipped(String),
}

/// The `vendor/<crate>` copies of a path engine at `root` (relative to the project unless
/// absolute) that exist on disk, with their entries for the root manifest. A path patch to a
/// missing directory fails every cargo command, so a crate without its copy gets no line.
fn path_patch_entries(project: &Path, root: &Path) -> PatchFrom {
    let dir = if root.is_absolute() {
        root.to_path_buf()
    } else {
        project.join(root)
    };
    let entries: Vec<(&'static str, Vec<String>)> = ENGINE_PATCHES
        .iter()
        .filter(|krate| dir.join("vendor").join(krate).join("Cargo.toml").is_file())
        .map(|krate| {
            (
                *krate,
                vec![engine_path_entry(root, "Cargo.toml", &format!("vendor/{krate}"))],
            )
        })
        .collect();
    if entries.is_empty() {
        PatchFrom::Skipped(format!(
            "{} has no vendor/ copies of {}",
            dir.display(),
            ENGINE_PATCHES.join(", ")
        ))
    } else {
        PatchFrom::Entries(entries)
    }
}

/// The patch source the project's own engine dependencies name: the first non-workspace engine
/// dependency's source, or `Skipped` when there is none, they disagree or they come from git (the
/// caller names a git source it knows, [`super::pin_move`]).
fn patch_from_dependencies(project: &Path) -> Result<PatchFrom, DistError> {
    let found = source_lines(project)?;
    let texts: BTreeSet<String> = found
        .iter()
        .filter_map(|(site, key)| {
            site.engine_source_text(project)
                .map(|text| format!("{text} {key}"))
        })
        .collect();
    let Some((site, _)) = found.first() else {
        return Ok(PatchFrom::Skipped("the project has no engine dependency".into()));
    };
    if texts.len() > 1 {
        return Ok(PatchFrom::Skipped(
            "the engine dependencies name more than one source".into(),
        ));
    }
    Ok(match &site.source {
        DepSource::Path(path) => {
            // The engine root relative to the project (kept relative, even outside it, so the
            // root manifest names no machine path the dependency lines do not).
            let root = strip_crate_suffix(path, &site.krate);
            let root = if is_absolute_text(&root) {
                PathBuf::from(root)
            } else {
                let manifest_dir = Path::new(&site.file).parent().unwrap_or(Path::new(""));
                normalize(&manifest_dir.join(&root))
            };
            path_patch_entries(project, &root)
        }
        // Which crates another commit has in `vendor/` is not known here, and a line for a crate it
        // lacks fails every cargo command.
        DepSource::Git { .. } => PatchFrom::Skipped(
            "the git reference of the engine dependencies is not the release of this engine".into(),
        ),
        DepSource::Registry { .. } => PatchFrom::Registry,
        DepSource::Workspace => PatchFrom::Skipped("the project has no engine dependency".into()),
    })
}

/// The comment line above a `[patch.crates-io]` table [`engine_patch_addition`] appends.
pub const ENGINE_PATCH_COMMENT: &str = "# The engine's patched copies of its dependencies (ADR-12561): Cargo applies [patch] only \
     from the build root.";

/// The engine patch lines the root manifest (text `root`) lacks, as a new text.
///
/// The source is `explicit` (`--engine`), else the project's engine dependencies: a path engine
/// patches from `<engine>/vendor/<crate>` (only copies that exist), a registry engine from nothing
/// ([`PatchAddition::Registry`]). A git engine needs `explicit`: [`ENGINE_PATCHES`] lists the copies
/// of this engine, and another tag may lack some of them.
/// A crate the root already patches, with any source or under another name (`package = "<crate>"`),
/// keeps its line. Missing lines go under an existing `[patch.crates-io]` header, or a new table
/// is appended; the result is re-parsed.
///
/// # Errors
///
/// As [`read_pin`] when the dependencies are read.
pub fn engine_patch_addition(
    project: &Path,
    root: &str,
    explicit: Option<&EngineSource>,
) -> Result<PatchAddition, DistError> {
    let from = match explicit {
        Some(EngineSource::Path(dir)) => path_patch_entries(project, dir),
        Some(EngineSource::Registry { .. }) => PatchFrom::Registry,
        Some(source) => PatchFrom::Entries(
            ENGINE_PATCHES
                .iter()
                .filter_map(|krate| patch_entries(source, "Cargo.toml", krate).map(|e| (*krate, e)))
                .collect(),
        ),
        None => patch_from_dependencies(project)?,
    };
    let entries = match from {
        PatchFrom::Entries(entries) => entries,
        PatchFrom::Registry => return Ok(PatchAddition::Registry),
        PatchFrom::Skipped(why) => return Ok(PatchAddition::Skipped(why)),
    };
    let parsed: toml::Table = match root.parse() {
        Ok(table) => table,
        Err(err) => {
            return Ok(PatchAddition::Manual(format!(
                "Cargo.toml does not parse: {}",
                err.message()
            )));
        }
    };
    let patched = parsed
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(toml::Value::as_table);
    // An entry patches `krate` by its key or, renamed, by `package = "<krate>"`; Cargo rejects a
    // second patch for the same crate.
    let patches = |table: &toml::Table, krate: &str| {
        table.contains_key(krate)
            || table
                .values()
                .any(|entry| entry.get("package").and_then(toml::Value::as_str) == Some(krate))
    };
    let missing: Vec<(&'static str, Vec<String>)> = entries
        .into_iter()
        .filter(|(krate, _)| patched.is_none_or(|table| !patches(table, krate)))
        .collect();
    if missing.is_empty() {
        return Ok(PatchAddition::Current);
    }
    let newline = if root.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<String> = missing
        .iter()
        .map(|(krate, entries)| format!("{krate} = {{ {} }}{newline}", entries.join(", ")))
        .collect();
    let mut out: Vec<String> = root.split_inclusive('\n').map(str::to_string).collect();
    let header = out.iter().position(|line| {
        let trimmed = line.trim();
        trimmed.starts_with('[')
            && !trimmed.starts_with("[[")
            && trimmed
                .trim_start_matches('[')
                .split(']')
                .next()
                .is_some_and(|inner| header_keys(inner) == ["patch", "crates-io"])
    });
    if let Some(at) = header {
        if !out[at].ends_with('\n') {
            out[at].push_str(newline);
        }
        for (offset, line) in lines.into_iter().enumerate() {
            out.insert(at + 1 + offset, line);
        }
    } else if patched.is_some() {
        return Ok(PatchAddition::Manual(
            "Cargo.toml writes [patch.crates-io] as dotted keys or an inline table; add the engine's \
             patch lines to it by hand"
                .into(),
        ));
    } else {
        if let Some(last) = out.last_mut()
            && !last.ends_with('\n')
        {
            last.push_str(newline);
        }
        if !out.is_empty() {
            out.push(newline.to_string());
        }
        out.push(format!(
            "{ENGINE_PATCH_COMMENT}{newline}[patch.crates-io]{newline}"
        ));
        out.extend(lines);
    }
    let text = out.concat();
    if let Err(err) = text.parse::<toml::Table>() {
        return Ok(PatchAddition::Manual(format!(
            "the patch lines would not parse in Cargo.toml ({}); add them by hand",
            err.message()
        )));
    }
    Ok(PatchAddition::Add {
        text,
        crates: missing.iter().map(|(krate, _)| *krate).collect(),
    })
}

/// Reads `Regia.toml [project] engine` (the legacy manifest name too, ADR-1388). `Ok(None)` when
/// the key is missing.
///
/// # Errors
///
/// `manifest_missing` without a manifest; `engine_requirement_invalid` for a value that is not a
/// requirement string; `io_error`.
pub fn read_requirement(project: &Path) -> Result<Option<EngineRequirement>, DistError> {
    let Some(path) = regia_core::brand::project_manifest(project) else {
        return Err(DistError::new(
            "manifest_missing",
            format!(
                "{} has no {}",
                project.display(),
                regia_core::brand::MANIFEST_FILE
            ),
        ));
    };
    let text = regia_core::regular_file::read_to_string(&path).map_err(|err| DistError::io(&path, &err))?;
    let table: toml::Table = toml::from_str(&text)
        .map_err(|err| DistError::new("manifest_invalid", format!("{}: {err}", path.display())))?;
    let Some(value) = table.get("project").and_then(|p| p.get("engine")) else {
        return Ok(None);
    };
    let invalid = |why: String| {
        DistError::new(
            "engine_requirement_invalid",
            format!("{}: [project] engine {why}", path.display()),
        )
    };
    let Some(text) = value.as_str() else {
        return Err(invalid("is not a string".into()));
    };
    EngineRequirement::parse(text)
        .map(Some)
        .map_err(|err| invalid(err.to_string()))
}

/// `text` (a `Regia.toml`) with `[project] engine = "<line>"`: the existing key's line is
/// replaced (indentation and a trailing comment kept); without one, the key is added after the
/// table's last key. Every other line is untouched. `None` when the text has no `[project]` table.
pub fn stamp_engine_line(text: &str, line: ReleaseLine) -> Option<String> {
    set_table_key(text, "project", "engine", &format!("\"{line}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir("dist_pin");
        for (rel, text) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        }
        dir
    }

    const GAME: &str = "[package]\nname = \"g\"\n\n[features]\nhot-reload = [\"dep:regia_dylib\"]\n\n\
[dependencies]\nregia = { path = \"/eng/old/crates/regia\" }\n\
regia_dylib = { path = \"/eng/old/crates/regia_dylib\", optional = true } # anchor\n\
serde = { version = \"1\", features = [\"derive\"] }\n\n\
[target.'cfg(target_os = \"android\")'.dependencies]\n\
regia_platform = { features = [\"a\", \"b\"], path = \"/eng/old/crates/regia_platform\", default-features = false }\n";

    #[test]
    fn reads_every_engine_dependency_line() {
        let dir = project(&[
            ("game/Cargo.toml", GAME),
            ("Cargo.toml", "[workspace]\nmembers = [\"game\"]\n"),
        ]);
        let pin = read_pin(&dir).expect("pin");
        let krates: Vec<_> = pin.sites.iter().map(|s| (s.krate.as_str(), s.line)).collect();
        assert_eq!(
            krates,
            vec![("regia", 8), ("regia_dylib", 9), ("regia_platform", 13)]
        );
        assert_eq!(
            pin.sites[0].source,
            DepSource::Path("/eng/old/crates/regia".into())
        );
        assert_eq!(pin.sources(&dir), vec!["path:/eng/old".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rewrite_changes_only_source_keys_and_is_idempotent() {
        let dir = project(&[("game/Cargo.toml", GAME)]);
        let source = EngineSource::Git {
            url: "https://example.com/regia.git".into(),
            tag: "v0.2.5".into(),
        };
        let edits = rewrite_pin(&dir, &source).expect("rewrite");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].changed_lines, 3);
        let text = &edits[0].text;
        assert!(text.contains(
            "regia_dylib = { git = \"https://example.com/regia.git\", tag = \"v0.2.5\", optional = true } # anchor\n"
        ), "{text}");
        assert!(text.contains(
            "regia_platform = { git = \"https://example.com/regia.git\", tag = \"v0.2.5\", features = [\"a\", \"b\"], default-features = false }\n"
        ), "{text}");
        assert!(text.contains("serde = { version = \"1\", features = [\"derive\"] }\n"));
        let parsed: toml::Table = toml::from_str(text).expect("still TOML");
        assert!(parsed.contains_key("dependencies"));
        std::fs::write(dir.join("game/Cargo.toml"), text).expect("write");
        assert!(
            rewrite_pin(&dir, &source).expect("again").is_empty(),
            "idempotent"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn relative_paths_are_written_per_manifest_depth() {
        let dir = project(&[
            (
                "Cargo.toml",
                "[package]\nname = \"q\"\n[dependencies]\nregia = { path = \"/x/crates/regia\" }\n",
            ),
            (
                "game/Cargo.toml",
                "[dependencies]\nregia = { path = \"/x/crates/regia\" }\n",
            ),
            ("a/b/Cargo.toml", "[dependencies]\nregia = \"0.2\"\n"),
        ]);
        let source = EngineSource::Path("vendor/regia-engine-0.2.5".into());
        let edits = rewrite_pin(&dir, &source).expect("rewrite");
        let by: std::collections::BTreeMap<_, _> =
            edits.iter().map(|e| (e.file.as_str(), e.text.as_str())).collect();
        assert!(by["Cargo.toml"].contains("regia = { path = \"vendor/regia-engine-0.2.5/crates/regia\" }"));
        assert!(
            by["game/Cargo.toml"]
                .contains("regia = { path = \"../vendor/regia-engine-0.2.5/crates/regia\" }")
        );
        assert!(
            by["a/b/Cargo.toml"]
                .contains("regia = { path = \"../../vendor/regia-engine-0.2.5/crates/regia\" }")
        );
        for (file, text) in &by {
            std::fs::write(dir.join(file), text).expect("write");
        }
        let pin = read_pin(&dir).expect("pin");
        assert_eq!(
            pin.sources(&dir),
            vec!["path:vendor/regia-engine-0.2.5".to_string()]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-10616: a path source in Windows' verbatim form (what `canonicalize` returns there) is
    /// pinned as `C:/…`; `//?/C:/…` makes Cargo fail with "invalid path url".
    #[test]
    fn verbatim_windows_path_sources_are_pinned_without_the_prefix() {
        let dir = project(&[(
            "Cargo.toml",
            "[package]\nname = \"q\"\n[dependencies]\nregia = { path = \"/x/crates/regia\" }\n",
        )]);
        let source = EngineSource::Path(r"\\?\C:\Users\me\AppData\Local\Regia\e".into());
        assert_eq!(source.to_string(), "path:C:/Users/me/AppData/Local/Regia/e");
        let edits = rewrite_pin(&dir, &source).expect("rewrite");
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0]
                .text
                .contains("regia = { path = \"C:/Users/me/AppData/Local/Regia/e/crates/regia\" }"),
            "{}",
            edits[0].text
        );
        assert!(!edits[0].text.contains("//?/"), "{}", edits[0].text);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn registry_sources_pin_the_exact_version() {
        let dir = project(&[(
            "Cargo.toml",
            "[dependencies]\nregia = { path = \"../e/crates/regia\" }\n",
        )]);
        let source = EngineSource::Registry {
            name: "studio".into(),
            version: regia_core::engine_version::EngineVersion::new(0, 2, 5),
        };
        let edits = rewrite_pin(&dir, &source).expect("rewrite");
        assert!(
            edits[0]
                .text
                .contains("regia = { version = \"=0.2.5\", registry = \"studio\" }")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn workspace_references_are_sites_but_not_rewritten() {
        let dir = project(&[
            (
                "Cargo.toml",
                "[workspace]\n[workspace.dependencies]\nregia = { path = \"/e/crates/regia\" }\n",
            ),
            (
                "game/Cargo.toml",
                "[dependencies]\nregia = { workspace = true }\nregia_dylib.workspace = true\n",
            ),
        ]);
        let pin = read_pin(&dir).expect("pin");
        assert_eq!(pin.sites.len(), 3);
        assert_eq!(pin.sites[1].source, DepSource::Workspace);
        assert_eq!(pin.sites[2].source, DepSource::Workspace);
        let edits = rewrite_pin(&dir, &EngineSource::Path("/f".into())).expect("rewrite");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].file, "Cargo.toml");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unsupported_layouts_are_refused_with_the_line() {
        for (text, line) in [
            ("[dependencies.regia]\npath = \"/e/crates/regia\"\n", 1),
            ("[dependencies]\nregia.path = \"/e/crates/regia\"\n", 2),
            ("[dependencies]\nregia = {\n  path = \"/e\" }\n", 2),
        ] {
            let dir = project(&[("Cargo.toml", text)]);
            let err = read_pin(&dir).expect_err(text);
            assert_eq!(err.code, "engine_dep_layout", "{text}");
            assert!(
                err.message.starts_with(&format!("Cargo.toml:{line}:")),
                "{}",
                err.message
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn engine_trees_target_and_git_are_not_walked() {
        let dep = "[dependencies]\nregia = { path = \"/e/crates/regia\" }\n";
        let dir = project(&[
            ("Cargo.toml", dep),
            ("target/x/Cargo.toml", dep),
            (".git/Cargo.toml", dep),
            ("vendor/regia-engine-0.2.5/regia-engine.release.ron", "()"),
            ("vendor/regia-engine-0.2.5/crates/regia_cli/Cargo.toml", dep),
            ("engine/crates/regia/Cargo.toml", dep),
            ("engine/Cargo.toml", dep),
        ]);
        let pin = read_pin(&dir).expect("pin");
        let files: Vec<_> = pin.sites.iter().map(|s| s.file.as_str()).collect();
        assert_eq!(files, vec!["Cargo.toml"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn path_sources_must_hold_every_pinned_crate() {
        let dir = project(&[
            (
                "Cargo.toml",
                "[dependencies]\nregia = { path = \"/e/crates/regia\" }\nregia_dylib = { path = \"/e/crates/regia_dylib\" }\n",
            ),
            ("rel/crates/regia/Cargo.toml", "[package]\n"),
        ]);
        let err = rewrite_pin(&dir, &EngineSource::Path("rel".into())).expect_err("missing crate");
        assert_eq!(err.code, "engine_crate_missing");
        assert!(err.message.contains("regia_dylib"), "{}", err.message);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_game_crate_named_like_an_engine_crate_is_the_projects_own() {
        let launcher = "[package]\nname = \"regia_arena_launcher\"\n\n[dependencies]\n\
                        regia = { path = \"/e/crates/regia\" }\n\
                        regia_arena = { path = \"../game\" }\n\n\
                        [dependencies.regia_arena_gen]\npath = \"../gen\"\n";
        let dir = project(&[
            ("game/Cargo.toml", "[package]\nname = \"regia_arena\"\n"),
            ("gen/Cargo.toml", "[package]\nname = \"regia_arena_gen\"\n"),
            ("launcher/Cargo.toml", launcher),
        ]);
        let pin = read_pin(&dir).expect("the table layout of an own crate is not refused");
        let keys: Vec<_> = pin.sites.iter().map(|s| s.krate.as_str()).collect();
        assert_eq!(keys, vec!["regia"]);

        let git = EngineSource::Git {
            url: "https://example.com/regia.git".into(),
            tag: "v0.2.5".into(),
        };
        let edits = rewrite_pin(&dir, &git).expect("rewrite");
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0].text.contains("regia_arena = { path = \"../game\" }\n"),
            "{}",
            edits[0].text
        );
        assert!(edits[0].text.contains("regia = { git = "), "{}", edits[0].text);

        // A path source holds only the engine's crates: the game must not count as a missing one.
        let release = regia_test_utils::unique_temp_dir("dist_pin_own_rel");
        std::fs::create_dir_all(release.join("crates/regia")).expect("crate dir");
        std::fs::write(release.join("crates/regia/Cargo.toml"), "[package]\n").expect("crate");
        let edits = rewrite_pin(&dir, &EngineSource::Path(release.clone())).expect("path rewrite");
        assert_eq!(edits[0].changed_lines, 1);
        for path in [dir, release] {
            std::fs::remove_dir_all(path).ok();
        }
    }

    #[test]
    fn crlf_manifests_keep_their_line_endings() {
        let dir = project(&[(
            "Cargo.toml",
            "[dependencies]\r\nregia = { path = \"/e/crates/regia\" }\r\n",
        )]);
        let edits = rewrite_pin(&dir, &EngineSource::Path("/f".into())).expect("rewrite");
        assert_eq!(
            edits[0].text,
            "[dependencies]\r\nregia = { path = \"/f/crates/regia\" }\r\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stamp_preserves_multiline_user_text_and_ignores_fake_headers_and_keys() {
        let line = ReleaseLine::pre_1_0(2);
        for quote in ["\"\"\"", "'".repeat(3).as_str()] {
            for ending in ["\n", "\r\n"] {
                let text = format!("[project]\nname = \"G\"\ndescription = {quote}\n[note]\nengine = \"keep this user text\"\n{quote}\n\n[steam]\n").replace('\n', ending);
                let old: toml::Table = toml::from_str(&text).expect("input");
                let stamped = stamp_engine_line(&text, line).expect("stamp");
                let parsed: toml::Table = toml::from_str(&stamped).expect("output");
                assert_eq!(parsed["project"]["engine"].as_str(), Some("0.2"));
                assert_eq!(parsed["project"]["description"], old["project"]["description"]);
                assert_eq!(stamped.replace(&format!("engine = \"0.2\"{ending}"), ""), text);
                assert_eq!(stamp_engine_line(&stamped, line), Some(stamped));
            }
        }
    }

    #[test]
    fn stamp_requires_an_explicit_project_header_and_keeps_nested_tables() {
        let line = ReleaseLine::pre_1_0(2);
        for text in [
            "[project.note]\ntext = 'keep'\n",
            "project.name = 'G'\n",
            "project = { name = 'G' }\n",
        ] {
            assert_eq!(stamp_engine_line(text, line), None, "{text}");
        }
        let text = "[project.note]\ntext = 'keep'\n[project]\nname = 'G'\n";
        let stamped = stamp_engine_line(text, line).expect("explicit parent after child");
        let parsed: toml::Table = toml::from_str(&stamped).expect("valid result");
        assert_eq!(parsed["project"]["engine"].as_str(), Some("0.2"));
        assert_eq!(parsed["project"]["note"]["text"].as_str(), Some("keep"));
    }

    #[test]
    fn stamp_replaces_or_inserts_the_engine_line() {
        let line = ReleaseLine::pre_1_0(2);
        let text = "[project]\nname = \"G\"\nengine = \"0.1\" # pinned\nversion = \"1\"\n\n[platforms.android]\nmin_sdk = 29\n";
        assert_eq!(
            stamp_engine_line(text, line).expect("stamp"),
            "[project]\nname = \"G\"\nengine = \"0.2\" # pinned\nversion = \"1\"\n\n[platforms.android]\nmin_sdk = 29\n"
        );
        let text = "[project]\nname = \"G\"\nid = \"a.b\"\n\n[steam]\nengine = \"x\"\n";
        assert_eq!(
            stamp_engine_line(text, line).expect("insert"),
            "[project]\nname = \"G\"\nid = \"a.b\"\nengine = \"0.2\"\n\n[steam]\nengine = \"x\"\n"
        );
        assert_eq!(
            stamp_engine_line("[project]\nname = \"G\"", line).expect("no newline"),
            "[project]\nname = \"G\"\nengine = \"0.2\"\n"
        );
        assert!(stamp_engine_line("[steam]\n", line).is_none());
        let once = stamp_engine_line(text, line).expect("insert");
        assert_eq!(stamp_engine_line(&once, line).expect("again"), once);
    }

    #[test]
    fn requirements_are_read_from_the_manifest() {
        let dir = project(&[(
            "Regia.toml",
            "[project]\nname = \"G\"\nid = \"a.b\"\nengine = \"0.1\"\n",
        )]);
        let req = read_requirement(&dir).expect("read").expect("present");
        assert_eq!(req.line(), ReleaseLine::pre_1_0(1));
        std::fs::write(dir.join("Regia.toml"), "[project]\nname = \"G\"\n").expect("write");
        assert_eq!(read_requirement(&dir).expect("read"), None);
        std::fs::write(dir.join("Regia.toml"), "[project]\nengine = \"latest\"\n").expect("write");
        assert_eq!(
            read_requirement(&dir).expect_err("bad").code,
            "engine_requirement_invalid"
        );
        std::fs::write(dir.join("Regia.toml"), "[project]\nengine = 2\n").expect("write");
        assert_eq!(
            read_requirement(&dir).expect_err("bad").code,
            "engine_requirement_invalid"
        );
        std::fs::remove_dir_all(&dir).ok();
        let empty = regia_test_utils::unique_temp_dir("dist_pin_none");
        assert_eq!(
            read_requirement(&empty).expect_err("none").code,
            "manifest_missing"
        );
        std::fs::remove_dir_all(&empty).ok();
    }

    #[test]
    fn path_sources_report_the_engine_root() {
        let site = |file: &str, path: &str| DepSite {
            file: file.into(),
            line: 1,
            krate: "regia".into(),
            source: DepSource::Path(path.into()),
        };
        let project = Path::new("/p");
        assert_eq!(
            site("game/Cargo.toml", "../vendor/e/crates/regia").engine_source_text(project),
            Some("path:vendor/e".into())
        );
        assert_eq!(
            site("game/Cargo.toml", "../../e/crates/regia").engine_source_text(project),
            Some("path:/e".into())
        );
        assert_eq!(
            site("Cargo.toml", "C:/e/crates/regia").engine_source_text(project),
            Some("path:C:/e".into())
        );
    }

    const PATCHED_ROOT: &str = "[workspace]\nmembers = [\"game\"]\n\n# engine copies\n[patch.crates-io]\n\
naga = { path = \"/eng/old/vendor/naga\" }\n\
wgpu-hal = { path = \"/eng/old/vendor/wgpu-hal\" } # hal\n\
serde = { path = \"../my-serde\" }\n\n[dependencies]\n";

    /// ADR-12561: the root patch lines follow the engine dependencies to a git tag, keep their
    /// trailing comment, and leave the game's own patches alone; a second rewrite changes nothing.
    #[test]
    fn engine_patch_lines_follow_a_git_pin() {
        let dir = project(&[("Cargo.toml", PATCHED_ROOT), ("game/Cargo.toml", GAME)]);
        let source = EngineSource::Git {
            url: "https://example.invalid/engine".into(),
            tag: "v9.9.9".into(),
        };
        let edits = rewrite_pin(&dir, &source).expect("rewrite");
        let root = edits
            .iter()
            .find(|e| e.file == "Cargo.toml")
            .expect("root edited");
        assert_eq!(root.changed_lines, 2);
        assert!(
            root.text
                .contains("naga = { git = \"https://example.invalid/engine\", tag = \"v9.9.9\" }\n"),
            "{}",
            root.text
        );
        assert!(
            root.text.contains(
                "wgpu-hal = { git = \"https://example.invalid/engine\", tag = \"v9.9.9\" } # hal\n"
            ),
            "{}",
            root.text
        );
        assert!(root.text.contains("serde = { path = \"../my-serde\" }\n"));
        for edit in &edits {
            std::fs::write(dir.join(&edit.file), &edit.text).expect("write");
        }
        assert!(rewrite_pin(&dir, &source).expect("again").is_empty());
        // The patch lines are not dependency sites: the pin still names one source.
        let pin = read_pin(&dir).expect("pin");
        assert!(pin.sites.iter().all(|site| site.file == "game/Cargo.toml"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-12561: a relative path source gives the root patch lines the engine's `vendor/<crate>`
    /// relative to the root manifest; a registry source, whose engine has no `vendor/` tree,
    /// removes them.
    #[test]
    fn engine_patch_lines_follow_path_and_registry_pins() {
        let dir = project(&[("Cargo.toml", PATCHED_ROOT), ("game/Cargo.toml", GAME)]);
        let edits = rewrite_pin(&dir, &EngineSource::Path("engine".into())).expect("path");
        let root = edits
            .iter()
            .find(|e| e.file == "Cargo.toml")
            .expect("root edited");
        assert!(
            root.text.contains("naga = { path = \"engine/vendor/naga\" }\n"),
            "{}",
            root.text
        );
        assert!(
            root.text
                .contains("wgpu-hal = { path = \"engine/vendor/wgpu-hal\" } # hal\n"),
            "{}",
            root.text
        );
        let game = edits
            .iter()
            .find(|e| e.file == "game/Cargo.toml")
            .expect("game edited");
        assert!(
            game.text
                .contains("regia = { path = \"../engine/crates/regia\" }"),
            "{}",
            game.text
        );

        let registry = EngineSource::Registry {
            name: "studio".into(),
            version: regia_core::engine_version::EngineVersion::new(9, 9, 9),
        };
        let edits = rewrite_pin(&dir, &registry).expect("registry");
        let root = edits
            .iter()
            .find(|e| e.file == "Cargo.toml")
            .expect("root edited");
        assert!(!root.text.contains("naga ="), "{}", root.text);
        assert!(!root.text.contains("wgpu-hal ="), "{}", root.text);
        assert!(root.text.contains("[patch.crates-io]\nserde = "), "{}", root.text);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-12561: a path engine without a `vendor/<crate>` loses that patch line (Cargo refuses a
    /// patch path that does not exist); the copy it has is kept.
    #[test]
    fn a_path_engine_without_the_vendored_copy_drops_its_patch_line() {
        let dir = project(&[
            ("Cargo.toml", PATCHED_ROOT),
            ("game/Cargo.toml", GAME),
            ("engine/crates/regia/Cargo.toml", "[package]\nname = \"regia\"\n"),
            (
                "engine/crates/regia_dylib/Cargo.toml",
                "[package]\nname = \"regia_dylib\"\n",
            ),
            (
                "engine/crates/regia_platform/Cargo.toml",
                "[package]\nname = \"regia_platform\"\n",
            ),
            ("engine/vendor/naga/Cargo.toml", "[package]\nname = \"naga\"\n"),
        ]);
        let edits = rewrite_pin(&dir, &EngineSource::Path("engine".into())).expect("rewrite");
        let root = edits
            .iter()
            .find(|e| e.file == "Cargo.toml")
            .expect("root edited");
        assert!(
            root.text.contains("naga = { path = \"engine/vendor/naga\" }\n"),
            "{}",
            root.text
        );
        assert!(!root.text.contains("wgpu-hal ="), "{}", root.text);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-12561: [`ENGINE_PATCHES`] is the engine root's `[patch.crates-io]` table minus the
    /// entries an engine crate already names by the same path (those reach a game without a patch).
    #[test]
    fn engine_patches_match_the_engine_root_patch_table() {
        let engine: toml::Table =
            toml::from_str(include_str!("../../../../Cargo.toml")).expect("engine manifest");
        let deps = engine
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();
        let path_of =
            |value: &toml::Value| value.get("path").and_then(toml::Value::as_str).map(str::to_owned);
        let patches = engine
            .get("patch")
            .and_then(|p| p.get("crates-io"))
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();
        let mut needed: Vec<&str> = patches
            .iter()
            .filter(|(name, value)| deps.get(name.as_str()).and_then(path_of) != path_of(value))
            .map(|(name, _)| name.as_str())
            .collect();
        needed.sort_unstable();
        let mut listed = ENGINE_PATCHES.to_vec();
        listed.sort_unstable();
        assert_eq!(needed, listed);
        for name in ENGINE_PATCHES {
            assert_eq!(
                patches.get(*name).and_then(path_of),
                Some(format!("vendor/{name}")),
                "{name}"
            );
        }
    }

    /// The root patch lines take the git tag the caller names, and none from a git dependency alone:
    /// another tag may lack some of the engine's copies (v0.9.1 has two of the five). A crate the root already
    /// patches (a fork) keeps its line and the missing one goes under the existing header.
    #[test]
    fn engine_patch_addition_takes_a_named_git_source() {
        let game = "[package]\nname = \"g\"\n\n[dependencies]\n\
regia = { git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }\n";
        let root = "[workspace]\nmembers = [\"game\"]\n";
        let dir = project(&[("game/Cargo.toml", game), ("Cargo.toml", root)]);
        assert!(matches!(
            engine_patch_addition(&dir, root, None).expect("plan"),
            PatchAddition::Skipped(_)
        ));
        let named = EngineSource::Git {
            url: "https://example.com/regia.git".into(),
            tag: "v0.9.2".into(),
        };
        let named = Some(&named);
        let PatchAddition::Add { text, crates } = engine_patch_addition(&dir, root, named).expect("plan")
        else {
            panic!("lines to add");
        };
        assert_eq!(crates, ["egui", "egui-wgpu", "naga", "wgpu-hal", "winit"]);
        assert_eq!(
            text,
            format!(
                "{root}\n{ENGINE_PATCH_COMMENT}\n[patch.crates-io]\n\
egui = {{ git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }}\n\
egui-wgpu = {{ git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }}\n\
naga = {{ git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }}\n\
wgpu-hal = {{ git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }}\n\
winit = {{ git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }}\n"
            )
        );
        assert_eq!(
            engine_patch_addition(&dir, &text, named).expect("replan"),
            PatchAddition::Current
        );

        let forked = "[workspace]\r\nmembers = [\"game\"]\r\n\r\n[patch.crates-io]\r\nnaga = { path = \"forks/naga\" }\r\n";
        let PatchAddition::Add { text, crates } = engine_patch_addition(&dir, forked, named).expect("plan")
        else {
            panic!("the missing line");
        };
        assert_eq!(crates, ["egui", "egui-wgpu", "wgpu-hal", "winit"]);
        assert_eq!(
            text,
            "[workspace]\r\nmembers = [\"game\"]\r\n\r\n[patch.crates-io]\r\n\
egui = { git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }\r\n\
egui-wgpu = { git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }\r\n\
wgpu-hal = { git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }\r\n\
winit = { git = \"https://example.com/regia.git\", tag = \"v0.9.2\" }\r\n\
naga = { path = \"forks/naga\" }\r\n"
        );
        let dotted =
            "[workspace]\nmembers = [\"game\"]\n\n[patch]\ncrates-io.naga = { path = \"forks/naga\" }\n";
        assert!(matches!(
            engine_patch_addition(&dir, dotted, named).expect("plan"),
            PatchAddition::Manual(_)
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A `[patch.crates-io]` entry under another name with `package = "<crate>"` already patches
    /// that crate: a second patch for it fails every cargo command, so no line is added for it.
    #[test]
    fn engine_patch_addition_counts_a_renamed_patch_entry() {
        let game = "[package]\nname = \"g\"\n\n[dependencies]\n\
regia = { git = \"https://example.com/regia.git\", tag = \"v0.9.0\" }\n";
        let renamed = "[workspace]\nmembers = [\"game\"]\n\n[patch.crates-io]\n\
naga-fork = { path = \"forks/naga\", package = \"naga\" }\n";
        let dir = project(&[("game/Cargo.toml", game), ("Cargo.toml", renamed)]);
        let named = EngineSource::Git {
            url: "https://example.com/regia.git".into(),
            tag: "v0.9.0".into(),
        };
        let PatchAddition::Add { text, crates } =
            engine_patch_addition(&dir, renamed, Some(&named)).expect("plan")
        else {
            panic!("the lines naga-fork does not cover");
        };
        assert_eq!(
            crates,
            ["egui", "egui-wgpu", "wgpu-hal", "winit"],
            "naga is patched as naga-fork"
        );
        let parsed: toml::Table = text.parse().expect("TOML");
        let patches = parsed["patch"]["crates-io"]
            .as_table()
            .expect("[patch.crates-io]");
        assert!(!patches.contains_key("naga"), "{text}");
        assert_eq!(
            patches["naga-fork"]["path"].as_str(),
            Some("forks/naga"),
            "the game's entry stays"
        );

        let every: String = ENGINE_PATCHES
            .iter()
            .map(|krate| format!("my-{krate} = {{ path = \"forks/{krate}\", package = \"{krate}\" }}\n"))
            .collect();
        let every = format!("[workspace]\nmembers = [\"game\"]\n\n[patch.crates-io]\n{every}");
        assert_eq!(
            engine_patch_addition(&dir, &every, Some(&named)).expect("plan"),
            PatchAddition::Current
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A path engine patches only from the `vendor/` copies it has; a registry engine and mixed
    /// sources add nothing.
    #[test]
    fn engine_patch_addition_path_registry_and_mixed() {
        let root = "[workspace]\nmembers = [\"game\"]\n";
        let path_game =
            "[package]\nname = \"g\"\n\n[dependencies]\nregia = { path = \"../../engine/crates/regia\" }\n";
        let top = project(&[("proj/game/Cargo.toml", path_game), ("proj/Cargo.toml", root)]);
        let dir = top.join("proj");
        assert!(matches!(
            engine_patch_addition(&dir, root, None).expect("plan"),
            PatchAddition::Skipped(_)
        ));
        let engine = top.join("engine");
        std::fs::create_dir_all(engine.join("vendor/naga")).expect("vendor");
        std::fs::write(engine.join("vendor/naga/Cargo.toml"), "").expect("naga");
        let PatchAddition::Add { text, crates } = engine_patch_addition(&dir, root, None).expect("plan")
        else {
            panic!("a path line");
        };
        assert_eq!(crates, ["naga"], "no line for the missing wgpu-hal copy");
        assert!(
            text.ends_with("[patch.crates-io]\nnaga = { path = \"../engine/vendor/naga\" }\n"),
            "{text}"
        );
        std::fs::remove_dir_all(&top).ok();

        let registry_game = "[package]\nname = \"g\"\n\n[dependencies]\nregia = \"0.9\"\n";
        let dir = project(&[("game/Cargo.toml", registry_game), ("Cargo.toml", root)]);
        assert_eq!(
            engine_patch_addition(&dir, root, None).expect("plan"),
            PatchAddition::Registry
        );
        std::fs::remove_dir_all(&dir).ok();

        let mixed = "[package]\nname = \"g\"\n\n[dependencies]\n\
regia = { git = \"https://example.com/regia.git\", tag = \"v1\" }\n\
regia_dylib = { git = \"https://example.com/regia.git\", tag = \"v2\" }\n";
        let dir = project(&[("game/Cargo.toml", mixed), ("Cargo.toml", root)]);
        assert!(matches!(
            engine_patch_addition(&dir, root, None).expect("plan"),
            PatchAddition::Skipped(_)
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-15746: `Regia.toml` engine-pin upgrades preserve `[profiles.<name>] texture_tier`
    /// verbatim and `upgrade_project` dry-run/write keeps build-profile tables untouched.
    #[test]
    fn kib_build_profile_tier_upgrade_preserves_serialized_profile_texture_tier() {
        let initial = "[project]\nname = \"Tiers\"\nid = \"com.example.tiers\"\n\n\
            [profiles.low]\nentry_levels = [\"levels/main.level.ron\"]\n\
            include = [\"textures/*.png\"]\ntexture_tier = \"LOW=1024\"\n";
        let current = regia_core::engine_version::CURRENT.line();
        let stamped = stamp_engine_line(initial, current).expect("stamp engine pin");
        assert!(stamped.contains(&format!("engine = \"{current}\"")), "{stamped}");
        assert!(
            stamped.contains("[profiles.low]") && stamped.contains("texture_tier = \"LOW=1024\""),
            "{stamped}"
        );

        let dir = project(&[("Regia.toml", &stamped)]);
        let args = crate::upgrade_project::UpgradeProjectArgs {
            project: dir.clone(),
            write: false,
            engine: None,
            json: false,
            backup: None,
        };
        crate::upgrade_project::run(&args).expect("upgrade-project dry-run");
        let after = std::fs::read_to_string(dir.join("Regia.toml")).expect("read Regia.toml");
        assert_eq!(after, stamped);
        std::fs::remove_dir_all(&dir).ok();
    }
}
