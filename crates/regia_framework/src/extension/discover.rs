// SPDX-License-Identifier: MPL-2.0
//! Discovery (`specs/57` § 2.5 step 1): finds `regia-plugin.toml` files under the discovery roots.
//!
//! Roots are scanned in the order given; inside a root, subdirectories in name order, so the
//! result is the same on every machine. A directory holding a manifest is never descended into.
//! Hidden directories and `target` are skipped, and the walk stops [`MAX_DEPTH`] levels down.
//! A manifest that does not parse becomes a diagnostic; it never stops the scan.

use std::path::{Path, PathBuf};

use super::cache::{CacheStats, DiscoveryCache};
use super::manifest::ExtensionManifest;
use super::project::ExtensionsConfig;
use super::resolver::{Diagnostic, DiscoveredManifest, Severity};

/// The manifest file name.
pub const MANIFEST_FILE: &str = "regia-plugin.toml";
/// How deep below a root the walk looks.
pub const MAX_DEPTH: usize = 6;

/// The info diagnostic of an engine extension a project extension of the same id replaced
/// (ADR-9850 (a)).
pub const EXTENSION_OVERRIDDEN: &str = "extension_overridden";

/// What [`discover`] found.
#[derive(Debug, Clone, Default)]
pub struct Discovery {
    /// Parsed manifests in discovery order; `path` is the extension directory.
    pub manifests: Vec<DiscoveredManifest>,
    /// Manifests that failed to parse (`manifest_invalid`, `manifest_too_new`, `path_escape`).
    pub diagnostics: Vec<Diagnostic>,
}

/// The discovery roots of a project (spec § 2.5 step 1): `<project>/extensions/`, the workspace
/// members of `<project>/Cargo.toml` (literal paths and `dir/*` globs), each `extension_paths`
/// entry, then `<engine>/extensions/`.
#[must_use]
pub fn project_roots(project: &Path, config: &ExtensionsConfig, engine: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![project.join("extensions")];
    roots.extend(workspace_members(project));
    roots.extend(config.extension_paths.iter().map(|p| project.join(p)));
    if let Some(engine) = engine {
        roots.push(engine.join("extensions"));
    }
    roots
}

/// The Cargo manifests of a project that name the engine's `regia` crate by path: the project
/// root's, then the `game/` and `launcher/` crates the templates make.
const ENGINE_DEP_MANIFESTS: [&str; 3] = ["Cargo.toml", "game/Cargo.toml", "launcher/Cargo.toml"];

/// The engine directory a development run of `project` discovers `<engine>/extensions/` under
/// (ADR-13370): `REGIA_ENGINE_DIR` when set, else the engine the project's Cargo manifests point at
/// through their `regia = { path = ".../crates/regia" }` dependency. `None` when neither names a
/// directory holding `extensions/`. Nothing is compiled in, so a packaged game finds no engine.
#[must_use]
pub fn dev_engine_dir(project: &Path) -> Option<PathBuf> {
    let env = regia_core::brand::env_var_os("REGIA_ENGINE_DIR").map(PathBuf::from);
    engine_dir_for(project, env.as_deref())
}

/// [`dev_engine_dir`] with the `REGIA_ENGINE_DIR` value passed in. A non-empty `env` overrides
/// manifest discovery and must hold `extensions/`; an invalid override returns `None`. Without
/// an override, uses the first project, game or launcher manifest whose `regia` path
/// dependency (under `[dependencies]` or `[workspace.dependencies]`) ends in `crates/regia` and
/// whose engine holds `extensions/`.
#[must_use]
pub fn engine_dir_for(project: &Path, env: Option<&Path>) -> Option<PathBuf> {
    let has_extensions = |dir: &Path| dir.join("extensions").is_dir();
    if let Some(env) = env.filter(|dir| !dir.as_os_str().is_empty()) {
        return has_extensions(env).then(|| env.to_path_buf());
    }
    ENGINE_DEP_MANIFESTS.iter().find_map(|relative| {
        let manifest = project.join(relative);
        let text = std::fs::read_to_string(&manifest).ok()?;
        let table = text.parse::<toml::Table>().ok()?;
        let crate_dir = regia_path_dependency(&table)?;
        let crate_dir = manifest.parent()?.join(crate_dir);
        let mut tail = crate_dir.components().rev();
        let is_engine_crate = tail.next().is_some_and(|c| c.as_os_str() == "regia")
            && tail.next().is_some_and(|c| c.as_os_str() == "crates");
        let engine = crate_dir.parent()?.parent()?.to_path_buf();
        (is_engine_crate && has_extensions(&engine)).then_some(engine)
    })
}

/// The `path` of the `regia` dependency of a Cargo manifest table.
fn regia_path_dependency(table: &toml::Table) -> Option<&str> {
    let in_dependencies = table.get("dependencies").and_then(|d| d.get("regia"));
    let in_workspace = table
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(|d| d.get("regia"));
    in_dependencies
        .into_iter()
        .chain(in_workspace)
        .find_map(|dep| dep.get("path").and_then(toml::Value::as_str))
}

/// Discovers the extensions of `project` (spec § 2.5 step 1 over [`project_roots`]) and applies
/// the override rule of ADR-9850 (a): a project extension (one found under a project root) wins
/// over an engine extension (under `<engine>/extensions/`) with the same id. The engine copy leaves
/// the discovery with an [`EXTENSION_OVERRIDDEN`] info diagnostic, so it is neither loaded nor a
/// `duplicate_id`. With `cache_file`, unchanged manifests come from the warm cache.
#[must_use]
pub fn discover_project(
    project: &Path,
    config: &ExtensionsConfig,
    engine: Option<&Path>,
    cache_file: Option<&Path>,
) -> Discovery {
    let roots = project_roots(project, config, engine);
    let mut discovery = match cache_file {
        Some(cache_file) => discover_cached(&roots, cache_file).0,
        None => discover(&roots),
    };
    if let Some(engine) = engine {
        apply_engine_overrides(&mut discovery, &engine.join("extensions"));
    }
    discovery
}

/// The override rule of ADR-9850 (a) on a finished discovery: every manifest under
/// `engine_extensions` whose id a manifest outside it also declares is removed, with an
/// [`EXTENSION_OVERRIDDEN`] info diagnostic naming both paths. Two copies inside the same side
/// (two project copies, or two engine copies) are left for the resolver's `duplicate_id`.
pub fn apply_engine_overrides(discovery: &mut Discovery, engine_extensions: &Path) {
    let in_engine = |path: &str| Path::new(path).starts_with(engine_extensions);
    let project_paths: std::collections::BTreeMap<String, String> = discovery
        .manifests
        .iter()
        .filter(|m| !in_engine(&m.path))
        .map(|m| (m.manifest.id.clone(), m.path.clone()))
        .rev()
        .collect();
    let mut kept = Vec::with_capacity(discovery.manifests.len());
    for found in std::mem::take(&mut discovery.manifests) {
        match project_paths
            .get(&found.manifest.id)
            .filter(|_| in_engine(&found.path))
        {
            Some(project_path) => discovery.diagnostics.push(Diagnostic {
                id: found.manifest.id.clone(),
                code: EXTENSION_OVERRIDDEN,
                severity: Severity::Info,
                message: format!(
                    "the project's `{project_path}` overrides the engine's `{}` ({} {} replaces {})",
                    found.path,
                    found.manifest.id,
                    discovery_version(&kept, project_path),
                    found.manifest.version,
                ),
            }),
            None => kept.push(found),
        }
    }
    discovery.manifests = kept;
}

fn discovery_version(kept: &[DiscoveredManifest], path: &str) -> String {
    kept.iter()
        .find(|m| m.path == path)
        .map(|m| m.manifest.version.to_string())
        .unwrap_or_default()
}

fn workspace_members(project: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(project.join("Cargo.toml")) else {
        return Vec::new();
    };
    let Ok(table) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let members = table
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for member in members.iter().filter_map(toml::Value::as_str) {
        if let Some(dir) = member.strip_suffix("/*") {
            out.extend(sorted_subdirs(&project.join(dir)));
        } else if !member.contains('*') {
            let dir = project.join(member);
            if dir.join(MANIFEST_FILE).is_file() {
                out.push(dir);
            }
        }
    }
    out.retain(|d| d.join(MANIFEST_FILE).is_file());
    out
}

fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && name != "target"
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

/// Hex BLAKE3 of manifest bytes, the hash the resolver folds into `resolved_hash`.
#[must_use]
pub fn hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Reads and checks one extension directory's manifest.
///
/// # Errors
///
/// A diagnostic with the manifest's error code (the directory name stands in for the id).
pub fn read_extension_dir(dir: &Path) -> Result<DiscoveredManifest, Diagnostic> {
    read_extension_dir_via(dir, None)
}

/// [`read_extension_dir`] that answers an unchanged manifest from `cache` instead of parsing it.
fn read_extension_dir_via(
    dir: &Path,
    mut cache: Option<&mut DiscoveryCache>,
) -> Result<DiscoveredManifest, Diagnostic> {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fail = |code: &'static str, message: String| Diagnostic {
        id: name.clone(),
        code,
        severity: Severity::Error,
        message,
    };
    let path = dir.join(MANIFEST_FILE);
    let bytes =
        std::fs::read(&path).map_err(|e| fail("manifest_invalid", format!("{}: {e}", path.display())))?;
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| fail("manifest_invalid", format!("{}: not UTF-8", path.display())))?;
    let shown = dir.display().to_string();
    let hash = hash_hex(&bytes);
    let cached = cache.as_deref_mut().and_then(|c| c.reuse(&shown, &hash));
    let manifest = match cached {
        Some(manifest) => manifest,
        None => {
            let manifest = ExtensionManifest::parse(&text)
                .map_err(|e| fail(e.code(), format!("{}: {e}", path.display())))?;
            if let Some(c) = cache {
                c.parsed(&shown, &hash, &manifest);
            }
            manifest
        }
    };
    if manifest.code.is_empty() && manifest.id != name {
        return Err(fail(
            "manifest_invalid",
            format!(
                "content-only extension `{}` must live in a directory of the same name (found `{name}`)",
                manifest.id
            ),
        ));
    }
    // A crate-published extension: the crate's `[package.metadata.regia] id` must name the same
    // extension (spec § 4.1). A crate without the table is not checked (ADR-7237).
    if let Some(crate_id) = crate_metadata_id(dir)
        && crate_id != manifest.id
    {
        return Err(fail(
            "manifest_invalid",
            format!(
                "extension `{}`: {} says `[package.metadata.regia] id = \"{crate_id}\"`; the two ids must match",
                manifest.id,
                dir.join("Cargo.toml").display()
            ),
        ));
    }
    Ok(DiscoveredManifest {
        manifest,
        path: shown,
        hash,
    })
}

/// `[package.metadata.regia] id` of the crate in `dir`, when `dir/Cargo.toml` has one.
fn crate_metadata_id(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let table = text.parse::<toml::Table>().ok()?;
    table
        .get("package")?
        .get("metadata")?
        .get("regia")?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

/// Scans `roots` in order (spec § 2.5 step 1).
#[must_use]
pub fn discover(roots: &[PathBuf]) -> Discovery {
    let _span = tracing::info_span!("extension_discover", roots = roots.len()).entered();
    let mut out = Discovery::default();
    for root in roots {
        walk(root, 0, &mut out, &mut None);
    }
    out
}

/// [`discover`] with the warm cache at `cache_file` (`<project>/.regia/extension-discovery.json`,
/// spec § 10): a manifest whose bytes hash as recorded is not parsed again. The result equals
/// [`discover`]'s; the counters say how many manifests were parsed and how many reused.
#[must_use]
pub fn discover_cached(roots: &[PathBuf], cache_file: &Path) -> (Discovery, CacheStats) {
    let _span = tracing::info_span!("extension_discover", roots = roots.len(), cached = true).entered();
    let mut out = Discovery::default();
    let mut cache = Some(DiscoveryCache::load(cache_file));
    for root in roots {
        walk(root, 0, &mut out, &mut cache);
    }
    let stats = cache.map(|c| c.finish(cache_file)).unwrap_or_default();
    (out, stats)
}

fn walk(dir: &Path, depth: usize, out: &mut Discovery, cache: &mut Option<DiscoveryCache>) {
    if dir.join(MANIFEST_FILE).is_file() {
        match read_extension_dir_via(dir, cache.as_mut()) {
            Ok(found) => {
                // The same directory reached twice (a workspace member under `extensions/`) is
                // one extension, not a duplicate.
                if !out.manifests.iter().any(|m| m.path == found.path) {
                    out.manifests.push(found);
                }
            }
            Err(diag) => out.diagnostics.push(diag),
        }
        return;
    }
    if depth >= MAX_DEPTH {
        return;
    }
    for sub in sorted_subdirs(dir) {
        walk(&sub, depth + 1, out, cache);
    }
}
