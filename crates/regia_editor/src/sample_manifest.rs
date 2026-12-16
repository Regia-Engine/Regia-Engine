// SPDX-License-Identifier: MPL-2.0
//! Makes a copied engine sample build outside the engine checkout (KI-ED-012).
//!
//! The samples of the checkout inherit from the engine workspace: `version.workspace = true`,
//! `regia = { workspace = true }`, `[lints] workspace = true`. Cargo refuses such a manifest once it
//! is copied out of the workspace. `standalone` resolves each inheritance against the workspace
//! manifest and points the engine crates at the checkout by absolute path, so the copy is an
//! ordinary project that builds anywhere the checkout exists.

use std::path::{Component, Path, PathBuf};

use toml::{Table, Value};

/// The manifest of a copied sample with every `workspace = true` resolved against `workspace`
/// (the engine's root `Cargo.toml` text); the engine crates become path dependencies under
/// `engine`. `Ok(None)` when `manifest` inherits nothing (it is already standalone).
///
/// Relative path dependencies written directly against the checkout (such as `../../crates/regia`
/// or `../procgen_common`) need the manifest's original directory to be rebased; use
/// [`standalone_from`] when that directory is known.
///
/// Comments in the manifest are not kept.
///
/// # Errors
///
/// A message when a manifest does not parse, or inherits a key the workspace does not define.
pub fn standalone(manifest: &str, workspace: &str, engine: &Path) -> Result<Option<String>, String> {
    standalone_impl(manifest, workspace, engine, None)
}

/// Like [`standalone`], and also rebases relative path dependencies of the manifest that were
/// written from `origin` (its original directory inside the checkout `engine`): any relative
/// `path` whose normalized target lies inside `engine` and outside `sample_root` becomes an
/// absolute path in `engine`, while paths inside `sample_root` (such as a local sub-crate or
/// `android/Cargo.toml`'s `path = ".."`) stay relative to the copy. On Windows that absolute
/// path is the drive path (`C:/...`), not the `\\?\` form `canonicalize` returns.
///
/// `Ok(None)` when `manifest` needs neither workspace resolution nor path rebasing.
///
/// # Errors
///
/// A message when a manifest does not parse, or inherits a key the workspace does not define.
pub fn standalone_from(
    manifest: &str,
    workspace: &str,
    engine: &Path,
    origin: &Path,
    sample_root: &Path,
) -> Result<Option<String>, String> {
    standalone_impl(manifest, workspace, engine, Some((origin, sample_root)))
}

fn standalone_impl(
    manifest: &str,
    workspace: &str,
    engine: &Path,
    origin: Option<(&Path, &Path)>,
) -> Result<Option<String>, String> {
    let mut table: Table = manifest
        .parse()
        .map_err(|err| format!("the sample's Cargo.toml: {err}"))?;
    let root: Table = workspace
        .parse()
        .map_err(|err| format!("the workspace Cargo.toml: {err}"))?;
    let shared = |name: &str| -> Option<&Table> { root.get("workspace")?.get(name)?.as_table() };
    let mut changed = false;

    // [package] keys: `version.workspace = true` parses as `version = { workspace = true }`.
    if let Some(package) = table.get_mut("package").and_then(Value::as_table_mut) {
        let keys: Vec<String> = package.keys().cloned().collect();
        for key in keys {
            if inherits(&package[&key]) {
                let value = shared("package")
                    .and_then(|p| p.get(&key))
                    .ok_or_else(|| format!("[workspace.package] has no `{key}`"))?;
                // A workspace file path is relative to the workspace root: it stays the checkout's file.
                let value = match value {
                    Value::String(path) if key == "license-file" || key == "readme" => {
                        Value::String(cargo_checkout_path(&engine.join(path)))
                    }
                    other => other.clone(),
                };
                package.insert(key, value);
                changed = true;
            }
        }
    }
    // [lints] workspace = true: the workspace's lint tables, copied.
    if table.get("lints").is_some_and(inherits) {
        let lints = shared("lints")
            .cloned()
            .ok_or("the workspace has no [workspace.lints]")?;
        table.insert("lints".into(), Value::Table(lints));
        changed = true;
    }
    // Dependencies, at the top and under [target.<cfg>].
    let dependencies = shared("dependencies").cloned().unwrap_or_default();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(deps) = table.get_mut(section).and_then(Value::as_table_mut) {
            changed |= resolve_dependencies(deps, &dependencies, engine, origin)?;
        }
    }
    if let Some(targets) = table.get_mut("target").and_then(Value::as_table_mut) {
        for (_, target) in targets.iter_mut() {
            let Some(target) = target.as_table_mut() else {
                continue;
            };
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(deps) = target.get_mut(section).and_then(Value::as_table_mut) {
                    changed |= resolve_dependencies(deps, &dependencies, engine, origin)?;
                }
            }
        }
    }
    if !changed {
        return Ok(None);
    }
    toml::to_string_pretty(&table)
        .map(Some)
        .map_err(|err| format!("the resolved Cargo.toml: {err}"))
}

/// Whether `value` is `{ workspace = true }` (possibly with more keys).
fn inherits(value: &Value) -> bool {
    value
        .as_table()
        .and_then(|t| t.get("workspace"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Lexically resolves `.` and `..` components without touching the filesystem.
///
/// A Windows verbatim path (`\\?\...`, what `canonicalize` returns) reports `.` and `..` as
/// `Normal` components, not `CurDir` and `ParentDir`. Those are resolved the same way, or
/// `manifest_dir.join("../../crates/regia")` still begins with the sample directory.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        if is_cur_dir(component) {
            continue;
        }
        if is_parent_dir(component) {
            if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                out.pop();
            } else if !out.has_root() {
                out.push("..");
            }
            continue;
        }
        out.push(component);
    }
    out
}

/// `CurDir`, or a verbatim-path `.` reported as `Normal`.
fn is_cur_dir(component: Component<'_>) -> bool {
    matches!(component, Component::CurDir) || matches!(component, Component::Normal(text) if text == ".")
}

/// `ParentDir`, or a verbatim-path `..` reported as `Normal`.
fn is_parent_dir(component: Component<'_>) -> bool {
    matches!(component, Component::ParentDir) || matches!(component, Component::Normal(text) if text == "..")
}

/// `path` as Cargo reads it: forward slashes, and without the `\\?\` prefix `canonicalize`
/// adds on Windows. Slash-flipping that prefix yields `//?/C:/...`, which Cargo does not open.
fn cargo_checkout_path(path: &Path) -> String {
    crate::save_all_dialog::user_path_text(&path.display().to_string()).replace('\\', "/")
}

/// If `rel` is a relative path from `manifest_dir` that resolves inside `engine` and outside
/// `sample_root`, returns that normalized checkout path with forward slashes.
fn rebase_checkout_path(rel: &str, manifest_dir: &Path, sample_root: &Path, engine: &Path) -> Option<String> {
    let dep = Path::new(rel);
    if dep.is_absolute() {
        return None;
    }
    let engine_norm = normalize_path(engine);
    let sample_norm = normalize_path(sample_root);
    let target = normalize_path(&manifest_dir.join(dep));
    if !target.starts_with(&engine_norm) || target.starts_with(&sample_norm) {
        return None;
    }
    Some(cargo_checkout_path(&target))
}

/// Replaces each inherited dependency of `deps` with the workspace's entry, and rebases relative
/// checkout paths when `origin` is given; answers whether any entry changed.
fn resolve_dependencies(
    deps: &mut Table,
    shared: &Table,
    engine: &Path,
    origin: Option<(&Path, &Path)>,
) -> Result<bool, String> {
    let mut changed = false;
    let names: Vec<String> = deps.keys().cloned().collect();
    for name in names {
        if !inherits(&deps[&name]) {
            if let Some((manifest_dir, sample_root)) = origin
                && let Some(entry) = deps.get_mut(&name).and_then(Value::as_table_mut)
                && let Some(rebased) = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .and_then(|rel| rebase_checkout_path(rel, manifest_dir, sample_root, engine))
            {
                entry.insert("path".into(), Value::String(rebased));
                changed = true;
            }
            continue;
        }
        let local = deps[&name].as_table().cloned().unwrap_or_default();
        let base = shared
            .get(&name)
            .ok_or_else(|| format!("[workspace.dependencies] has no `{name}`"))?;
        let mut resolved = match base {
            Value::String(version) => {
                let mut t = Table::new();
                t.insert("version".into(), Value::String(version.clone()));
                t
            }
            Value::Table(t) => t.clone(),
            _ => return Err(format!("[workspace.dependencies] `{name}` is not a dependency")),
        };
        // The workspace's relative path becomes the checkout's.
        if let Some(Value::String(path)) = resolved.get("path").cloned() {
            let absolute = normalize_path(&engine.join(path));
            resolved.insert("path".into(), Value::String(cargo_checkout_path(&absolute)));
        }
        // What the member adds: its features join the workspace's; `optional` is the member's own.
        if let Some(Value::Array(extra)) = local.get("features") {
            let mut features = match resolved.remove("features") {
                Some(Value::Array(existing)) => existing,
                _ => Vec::new(),
            };
            for feature in extra {
                if !features.contains(feature) {
                    features.push(feature.clone());
                }
            }
            resolved.insert("features".into(), Value::Array(features));
        }
        for key in ["optional", "default-features", "package"] {
            if let Some(value) = local.get(key) {
                resolved.insert(key.into(), value.clone());
            }
        }
        // A bare version with nothing else stays the short form.
        let value = if resolved.len() == 1 && resolved.contains_key("version") {
            resolved.remove("version").unwrap_or(Value::Boolean(false))
        } else {
            Value::Table(resolved)
        };
        deps.insert(name, value);
        changed = true;
    }
    Ok(changed)
}

/// Rewrites every `Cargo.toml` of the copy at `copy` (a copy of a sample of the checkout `engine`)
/// that inherits from the engine workspace; answers the files it changed (relative paths).
///
/// Prefer [`standalone_tree_from`] when the copied sample's original directory inside `engine` is
/// known so relative path dependencies into the checkout are rebased too.
///
/// # Errors
///
/// A message when the workspace manifest is unreadable or a manifest cannot be resolved or written.
pub fn standalone_tree(copy: &Path, engine: &Path) -> Result<Vec<String>, String> {
    standalone_tree_impl(copy, None, engine)
}

/// Like [`standalone_tree`], using `source` (the original sample directory inside `engine`) to
/// rebase relative path dependencies that point outside `source` into `engine`, while leaving
/// paths inside the copied sample relative.
///
/// # Errors
///
/// A message when the workspace manifest is unreadable or a manifest cannot be resolved or written.
pub fn standalone_tree_from(copy: &Path, source: &Path, engine: &Path) -> Result<Vec<String>, String> {
    standalone_tree_impl(copy, Some(source), engine)
}

fn standalone_tree_impl(copy: &Path, source: Option<&Path>, engine: &Path) -> Result<Vec<String>, String> {
    let workspace = std::fs::read_to_string(engine.join("Cargo.toml"))
        .map_err(|err| format!("{}: {err}", engine.join("Cargo.toml").display()))?;
    let mut changed = Vec::new();
    let mut stack = vec![copy.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && entry.file_name() == "Cargo.toml" {
                let text =
                    std::fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
                let origin_buf = source.map(|src| {
                    let rel_dir = path
                        .parent()
                        .and_then(|parent| parent.strip_prefix(copy).ok())
                        .unwrap_or_else(|| Path::new(""));
                    src.join(rel_dir)
                });
                let origin = source.zip(origin_buf.as_deref()).map(|(src, dir)| (dir, src));
                if let Some(resolved) = standalone_impl(&text, &workspace, engine, origin)
                    .map_err(|err| format!("{}: {err}", path.display()))?
                {
                    std::fs::write(&path, resolved).map_err(|err| format!("{}: {err}", path.display()))?;
                    changed.push(
                        path.strip_prefix(copy)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
    }
    // Cargo reads `[patch.crates-io]` only from the root manifest, and the copy is its own root: the
    // engine's patch table (vendored wgpu-hal, naga and others) is copied to it, or regia_render's
    // build script stops the copy's native build.
    if changed.iter().any(|name| name == "Cargo.toml") {
        let path = copy.join("Cargo.toml");
        let text = std::fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        if let Some(patched) = with_engine_patches(&text, &workspace, engine)
            .map_err(|err| format!("{}: {err}", path.display()))?
        {
            std::fs::write(&path, patched).map_err(|err| format!("{}: {err}", path.display()))?;
        }
    }
    changed.sort();
    Ok(changed)
}

/// `manifest` with the engine's `[patch.crates-io]` entries added, each pointing into `engine` by
/// absolute path. Entries the manifest already patches are kept as written; an engine patch whose
/// path a `[workspace.dependencies]` entry also names is skipped, since the path dependency itself
/// carries that crate. `Ok(None)` when nothing is added.
fn with_engine_patches(manifest: &str, workspace: &str, engine: &Path) -> Result<Option<String>, String> {
    let root: Table = workspace
        .parse()
        .map_err(|err| format!("the workspace Cargo.toml: {err}"))?;
    let Some(patches) = root
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(Value::as_table)
    else {
        return Ok(None);
    };
    let path_of = |value: &Value| value.get("path").and_then(Value::as_str).map(str::to_owned);
    let shared = root
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(Value::as_table);
    let mut table: Table = manifest
        .parse()
        .map_err(|err| format!("the sample's Cargo.toml: {err}"))?;
    let patch = table
        .entry("patch")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or("`patch` is not a table")?
        .entry("crates-io")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or("`patch.crates-io` is not a table")?;
    let mut added = false;
    for (name, value) in patches {
        let Some(path) = path_of(value) else { continue };
        if shared.and_then(|d| d.get(name)).and_then(path_of).as_deref() == Some(path.as_str())
            || patch.contains_key(name)
        {
            continue;
        }
        let mut entry = Table::new();
        entry.insert(
            "path".into(),
            Value::String(cargo_checkout_path(&engine.join(&path))),
        );
        patch.insert(name.clone(), Value::Table(entry));
        added = true;
    }
    if !added {
        return Ok(None);
    }
    toml::to_string_pretty(&table)
        .map(Some)
        .map_err(|err| format!("the patched Cargo.toml: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKSPACE: &str = r#"
[workspace]
members = ["crates/*", "samples/*"]
[workspace.package]
version = "0.6.0"
edition = "2024"
publish = false
license-file = "LICENSE.md"
[workspace.lints.rust]
unsafe_code = "deny"
[workspace.dependencies]
regia = { path = "crates/regia" }
regia_core = { path = "crates/regia_core", features = ["serde"] }
serde_json = "1.0"
ron = { version = "0.9", default-features = false }
"#;

    const SAMPLE: &str = r#"
[package]
name = "demo"
version.workspace = true
edition.workspace = true
publish.workspace = true
license-file.workspace = true

[lints]
workspace = true

[dependencies]
regia = { workspace = true }
regia_core = { workspace = true, features = ["extra"] }
serde_json = { workspace = true }
ron = { workspace = true, optional = true }
local = { path = "local" }

[dev-dependencies]
serde_json.workspace = true
"#;

    #[test]
    fn every_inheritance_is_resolved_and_engine_crates_become_absolute_paths() {
        let engine = Path::new("/engine");
        let out = standalone(SAMPLE, WORKSPACE, engine)
            .expect("resolves")
            .expect("changed");
        let table: Table = out.parse().expect("valid toml");
        assert!(
            !out.contains("workspace = true") && !out.contains("workspace.true"),
            "{out}"
        );
        assert_eq!(table["package"]["version"].as_str(), Some("0.6.0"));
        assert_eq!(table["package"]["edition"].as_str(), Some("2024"));
        assert_eq!(table["package"]["publish"].as_bool(), Some(false));
        assert_eq!(
            table["package"]["license-file"].as_str(),
            Some("/engine/LICENSE.md"),
            "a workspace file path stays the checkout's file"
        );
        assert_eq!(table["lints"]["rust"]["unsafe_code"].as_str(), Some("deny"));
        let deps = &table["dependencies"];
        assert_eq!(deps["regia"]["path"].as_str(), Some("/engine/crates/regia"));
        assert_eq!(
            deps["regia_core"]["path"].as_str(),
            Some("/engine/crates/regia_core")
        );
        let features: Vec<&str> = deps["regia_core"]["features"]
            .as_array()
            .expect("features")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            features,
            ["serde", "extra"],
            "the workspace's features, then the member's"
        );
        assert_eq!(
            deps["serde_json"].as_str(),
            Some("1.0"),
            "a bare version stays short"
        );
        assert_eq!(deps["ron"]["version"].as_str(), Some("0.9"));
        assert_eq!(deps["ron"]["optional"].as_bool(), Some(true));
        assert_eq!(deps["ron"]["default-features"].as_bool(), Some(false));
        assert_eq!(
            deps["local"]["path"].as_str(),
            Some("local"),
            "a member's own path is kept"
        );
        assert_eq!(table["dev-dependencies"]["serde_json"].as_str(), Some("1.0"));
    }

    #[test]
    fn a_standalone_manifest_is_left_alone_and_a_missing_workspace_key_is_named() {
        let own = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n";
        assert_eq!(standalone(own, WORKSPACE, Path::new("/e")), Ok(None));
        let bad = "[package]\nname = \"x\"\n[dependencies]\nnope = { workspace = true }\n";
        let err = standalone(bad, WORKSPACE, Path::new("/e")).expect_err("not in the workspace");
        assert!(err.contains("`nope`"), "{err}");
    }

    #[test]
    fn relative_checkout_paths_are_rebased_while_internal_and_external_paths_stay_put() {
        let manifest = r#"
[package]
name = "net_demo"
version = "0.1.0"

[dependencies]
regia = { path = "../../crates/regia", default-features = false, features = ["net"] }
procgen_common = { path = "../procgen_common" }
local = { path = "local" }
outside = { path = "../../../other_repo/crate" }
pinned = { path = "/opt/pinned" }

[dev-dependencies]
regia_input = { path = "../../crates/regia_input" }

[target.'cfg(unix)'.dependencies]
regia_core = { path = "../../crates/regia_core" }
"#;
        let engine = Path::new("/engine");
        let sample_root = Path::new("/engine/samples/net_demo");
        let out = standalone_from(manifest, WORKSPACE, engine, sample_root, sample_root)
            .expect("resolves")
            .expect("changed");
        let table: Table = out.parse().expect("valid toml");
        assert_eq!(
            table["dependencies"]["regia"]["path"].as_str(),
            Some("/engine/crates/regia")
        );
        assert_eq!(
            table["dependencies"]["regia"]["default-features"].as_bool(),
            Some(false)
        );
        assert_eq!(
            table["dependencies"]["procgen_common"]["path"].as_str(),
            Some("/engine/samples/procgen_common")
        );
        assert_eq!(
            table["dependencies"]["local"]["path"].as_str(),
            Some("local"),
            "paths inside the copied sample stay relative"
        );
        assert_eq!(
            table["dependencies"]["outside"]["path"].as_str(),
            Some("../../../other_repo/crate"),
            "paths escaping the checkout are not rewritten"
        );
        assert_eq!(
            table["dependencies"]["pinned"]["path"].as_str(),
            Some("/opt/pinned"),
            "already-absolute paths are not rewritten"
        );
        assert_eq!(
            table["dev-dependencies"]["regia_input"]["path"].as_str(),
            Some("/engine/crates/regia_input")
        );
        assert_eq!(
            table["target"]["cfg(unix)"]["dependencies"]["regia_core"]["path"].as_str(),
            Some("/engine/crates/regia_core")
        );
    }

    #[test]
    fn nested_manifest_keeps_parent_path_inside_sample_relative_and_rebases_checkout_paths() {
        let android_manifest = r#"
[package]
name = "demo_android"
version = "0.1.0"

[dependencies]
demo = { path = ".." }
regia = { path = "../../../crates/regia" }
"#;
        let engine = Path::new("/engine");
        let sample_root = Path::new("/engine/samples/demo");
        let origin = Path::new("/engine/samples/demo/android");
        let out = standalone_from(android_manifest, WORKSPACE, engine, origin, sample_root)
            .expect("resolves")
            .expect("changed");
        let table: Table = out.parse().expect("valid toml");
        assert_eq!(
            table["dependencies"]["demo"]["path"].as_str(),
            Some(".."),
            "nested manifest still points at the copied sample root"
        );
        assert_eq!(
            table["dependencies"]["regia"]["path"].as_str(),
            Some("/engine/crates/regia")
        );
    }

    /// `std::fs::canonicalize` on Windows returns a verbatim path (`\\?\C:\...`). In that form
    /// `.` and `..` are `Normal` components, so a normalize that only pops `ParentDir` leaves the
    /// sample directory in the joined path and refuses to rebase. The path written for Cargo must
    /// also drop the verbatim prefix: slash-flipping `\\?\C:\...` produces `//?/C:/...`.
    #[test]
    #[cfg(windows)]
    fn verbatim_manifest_dir_rebases_the_regia_path_without_the_prefix() {
        let manifest = r#"
[package]
name = "net_demo"
version = "0.1.0"

[dependencies]
regia = { path = "../../crates/regia" }
procgen_common = { path = "../procgen_common" }
local = { path = "local" }
outside = { path = "../../../other_repo/crate" }

[target.'cfg(windows)'.dependencies]
demo = { path = ".." }
"#;
        let engine = Path::new(r"\\?\C:\engine");
        let sample_root = Path::new(r"\\?\C:\engine\samples\net_demo");
        let out = standalone_from(manifest, WORKSPACE, engine, sample_root, sample_root)
            .expect("resolves")
            .expect("changed");
        let table: Table = out.parse().expect("valid toml");
        assert_eq!(
            table["dependencies"]["regia"]["path"].as_str(),
            Some("C:/engine/crates/regia"),
            "{out}"
        );
        assert_eq!(
            table["dependencies"]["procgen_common"]["path"].as_str(),
            Some("C:/engine/samples/procgen_common"),
            "{out}"
        );
        assert_eq!(
            table["dependencies"]["local"]["path"].as_str(),
            Some("local"),
            "a path inside the sample stays relative"
        );
        assert_eq!(
            table["dependencies"]["outside"]["path"].as_str(),
            Some("../../../other_repo/crate"),
            "a path that leaves the checkout stays relative"
        );
        assert!(
            !out.contains("//?/"),
            "a verbatim prefix must not be slash-flipped into the manifest: {out}"
        );
    }

    /// A workspace path joined onto a verbatim engine root (`canonicalize`'s `\\?\C:\...`) is
    /// written as a drive path Cargo can open, not `//?/C:/...`.
    #[test]
    #[cfg(windows)]
    fn verbatim_engine_root_writes_workspace_paths_without_the_prefix() {
        let engine = Path::new(r"\\?\C:\engine");
        let out = standalone(SAMPLE, WORKSPACE, engine)
            .expect("resolves")
            .expect("changed");
        let table: Table = out.parse().expect("valid toml");
        assert_eq!(
            table["dependencies"]["regia"]["path"].as_str(),
            Some("C:/engine/crates/regia"),
            "{out}"
        );
        assert_eq!(
            table["package"]["license-file"].as_str(),
            Some("C:/engine/LICENSE.md"),
            "{out}"
        );
        assert!(!out.contains("//?/"), "{out}");
    }

    #[test]
    fn the_copy_root_gets_the_engine_patch_table_and_sub_crates_do_not() {
        let workspace = format!(
            "{WORKSPACE}\n[patch.crates-io]\nnaga = {{ path = \"vendor/naga\" }}\n\
             wgpu-hal = {{ path = \"vendor/wgpu-hal\" }}\nregia = {{ path = \"crates/regia\" }}\n"
        );
        let dir = regia_test_utils::unique_temp_dir("sample-patch");
        let (engine, copy) = (dir.join("engine"), dir.join("copy"));
        std::fs::create_dir_all(&engine).expect("engine dir");
        std::fs::create_dir_all(copy.join("local")).expect("copy dir");
        std::fs::write(engine.join("Cargo.toml"), &workspace).expect("engine manifest");
        std::fs::write(copy.join("Cargo.toml"), SAMPLE).expect("sample manifest");
        let sub = "[package]\nname = \"local\"\nversion.workspace = true\n";
        std::fs::write(copy.join("local/Cargo.toml"), sub).expect("sub manifest");

        let changed = standalone_tree(&copy, &engine).expect("resolves");
        assert_eq!(changed, ["Cargo.toml", "local/Cargo.toml"]);
        let root: Table = std::fs::read_to_string(copy.join("Cargo.toml"))
            .expect("read root")
            .parse()
            .expect("valid toml");
        let patch = root["patch"]["crates-io"].as_table().expect("[patch.crates-io]");
        let naga = patch["naga"]["path"].as_str().expect("naga path");
        assert!(
            naga.ends_with("engine/vendor/naga") && Path::new(naga).is_absolute(),
            "{naga}"
        );
        assert!(patch.contains_key("wgpu-hal"), "{patch:?}");
        // `regia` reaches the copy through its path dependency, not a patch.
        assert!(!patch.contains_key("regia"), "{patch:?}");
        let sub = std::fs::read_to_string(copy.join("local/Cargo.toml")).expect("read sub");
        assert!(!sub.contains("patch"), "{sub}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
