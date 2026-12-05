// SPDX-License-Identifier: MPL-2.0
//! Makes a copied engine sample build outside the engine checkout (KI-ED-012).
//!
//! The samples of the checkout inherit from the engine workspace: `version.workspace = true`,
//! `regia = { workspace = true }`, `[lints] workspace = true`. Cargo refuses such a manifest once it
//! is copied out of the workspace. `standalone` resolves each inheritance against the workspace
//! manifest and points the engine crates at the checkout by absolute path, so the copy is an
//! ordinary project that builds anywhere the checkout exists.

use std::path::Path;

use toml::{Table, Value};

/// The manifest of a copied sample with every `workspace = true` resolved against `workspace`
/// (the engine's root `Cargo.toml` text); the engine crates become path dependencies under
/// `engine`. `Ok(None)` when `manifest` inherits nothing (it is already standalone).
///
/// Comments in the manifest are not kept.
///
/// # Errors
///
/// A message when a manifest does not parse, or inherits a key the workspace does not define.
pub fn standalone(manifest: &str, workspace: &str, engine: &Path) -> Result<Option<String>, String> {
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
                        Value::String(engine.join(path).to_string_lossy().replace('\\', "/"))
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
            changed |= resolve_dependencies(deps, &dependencies, engine)?;
        }
    }
    if let Some(targets) = table.get_mut("target").and_then(Value::as_table_mut) {
        for (_, target) in targets.iter_mut() {
            let Some(target) = target.as_table_mut() else {
                continue;
            };
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(deps) = target.get_mut(section).and_then(Value::as_table_mut) {
                    changed |= resolve_dependencies(deps, &dependencies, engine)?;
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

/// Replaces each inherited dependency of `deps` with the workspace's entry; answers whether any was.
fn resolve_dependencies(deps: &mut Table, shared: &Table, engine: &Path) -> Result<bool, String> {
    let mut changed = false;
    let names: Vec<String> = deps.keys().cloned().collect();
    for name in names {
        if !inherits(&deps[&name]) {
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
            let absolute = engine.join(path);
            resolved.insert(
                "path".into(),
                Value::String(absolute.to_string_lossy().replace('\\', "/")),
            );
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
/// # Errors
///
/// A message when the workspace manifest is unreadable or a manifest cannot be resolved or written.
pub fn standalone_tree(copy: &Path, engine: &Path) -> Result<Vec<String>, String> {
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
                if let Some(resolved) = standalone(&text, &workspace, engine)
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
    changed.sort();
    Ok(changed)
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
}
