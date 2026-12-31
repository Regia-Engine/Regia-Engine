// SPDX-License-Identifier: MPL-2.0
//! The `project` section of `regia doctor`: the build-root settings a game workspace needs for the
//! engine to build and cook the way it does in the engine's own workspace (ADR-14773).
//!
//! Cargo reads several settings only from the build root (the root `Cargo.toml` and the
//! `.cargo/config.toml` files of the directory a build runs in and its parents), so an engine
//! crate cannot carry them to a game. Each check here reads those files and says what is missing:
//!
//! - `patch_table`: the root `[patch.crates-io]` names the engine's `naga` and `wgpu-hal` copies
//!   from the same source as the engine dependencies (ADR-12561);
//! - `cxxflags_env`: every engine `CXXFLAGS_<triple>` in `[env]` with the engine's value (ADR-7878);
//! - `path_remap`: some `--remap-path-prefix` rustflag (ADR-10370);
//! - `windows_stack`: the game binary's 8 MiB main-thread stack on Windows (ADR-5181);
//! - `feature_sdks`: the SDKs and tools the enabled engine features build against;
//! - `dev_opt_level`: optimized dependencies in dev builds (information only).
//!
//! [`ProjectFiles::load`] reads the files once; every check is a pure function of it (and, for
//! `feature_sdks`, of the probe's environment and tools), so the tests run on fixture trees.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use regia_project_upgrade::distribution::{DepSource, ENGINE_PATCHES, EnginePin, read_pin};
use regia_templates::{ENGINE_CXXFLAGS, engine_cxxflags_key, engine_cxxflags_line};

use super::{Check, CheckStatus, Probe};

/// The report section of these checks.
const S: &str = "project";

/// The command that writes every root setting `regia upgrade-project` knows (ADR-14451).
const UPGRADE_FIX: &str = "regia upgrade-project --write";

/// One `.cargo/config.toml` (or legacy `.cargo/config`) Cargo reads for a build in the project.
#[derive(Debug, Clone)]
pub(super) struct ConfigFile {
    /// Where it is.
    pub(super) path: PathBuf,
    /// Its parsed text (an empty table when it does not parse).
    pub(super) table: toml::Table,
}

/// One crate of the project that depends on an engine crate.
#[derive(Debug, Clone)]
pub(super) struct GameCrate {
    /// The manifest, relative to the project, with `/` separators.
    pub(super) file: String,
    /// The parsed manifest.
    pub(super) manifest: toml::Table,
    /// Whether the crate builds a binary (`src/main.rs` or a `[[bin]]` target).
    pub(super) binary: bool,
    /// The build script's text (`package.build`, else `build.rs`), when it has one.
    pub(super) build_script: Option<String>,
}

/// The files the project checks read, loaded once.
#[derive(Debug, Clone)]
pub(super) struct ProjectFiles {
    /// The project directory, absolute and normalized.
    pub(super) project: PathBuf,
    /// The root `Cargo.toml`, when it exists and parses.
    pub(super) root_manifest: Option<toml::Table>,
    /// The engine dependency lines, or why they could not be read.
    pub(super) pin: Result<EnginePin, String>,
    /// The engine root of a path engine, absolute and normalized.
    pub(super) engine_root: Option<PathBuf>,
    /// The [`ENGINE_PATCHES`] crates the path engine has a `vendor/<crate>` copy of.
    pub(super) vendor_copies: Vec<&'static str>,
    /// The Cargo configuration files, nearest first.
    pub(super) configs: Vec<ConfigFile>,
    /// Every manifest with an engine dependency.
    pub(super) crates: Vec<GameCrate>,
}

impl ProjectFiles {
    /// Reads the project at `project`: its root manifest, the engine dependency lines and the
    /// manifests and build scripts that hold them, and the Cargo configuration in the project, in
    /// every parent directory and in `cargo_home`.
    pub(super) fn load(project: &Path, cargo_home: Option<&Path>) -> Self {
        let absolute = PathBuf::from(normalize_text(
            &std::path::absolute(project)
                .unwrap_or_else(|_| project.to_path_buf())
                .to_string_lossy(),
        ));
        let root_manifest = read_table(&project.join("Cargo.toml"));
        let pin = read_pin(project).map_err(|err| format!("{}: {}", err.code, err.message));
        let engine_root = pin.as_ref().ok().and_then(|pin| path_engine_root(pin, &absolute));
        let vendor_copies = engine_root.as_ref().map_or_else(Vec::new, |root| {
            ENGINE_PATCHES
                .iter()
                .copied()
                .filter(|krate| root.join("vendor").join(krate).join("Cargo.toml").is_file())
                .collect()
        });
        let crates = pin
            .as_ref()
            .map_or_else(|_| Vec::new(), |pin| game_crates(project, pin));
        Self {
            project: absolute,
            root_manifest,
            pin,
            engine_root,
            vendor_copies,
            configs: config_chain(project, cargo_home),
            crates,
        }
    }
}

/// A TOML file's table, or `None` when it is missing or does not parse.
fn read_table(path: &Path) -> Option<toml::Table> {
    std::fs::read_to_string(path).ok()?.parse().ok()
}

/// The Cargo configuration files a build in `project` reads, nearest first: `.cargo/config.toml`
/// (or the legacy `.cargo/config`) in the project and each parent directory, then `cargo_home`'s.
fn config_chain(project: &Path, cargo_home: Option<&Path>) -> Vec<ConfigFile> {
    let start = std::path::absolute(project).unwrap_or_else(|_| project.to_path_buf());
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |dir: &Path, out: &mut Vec<ConfigFile>| {
        for name in ["config.toml", "config"] {
            let path = dir.join(name);
            if path.is_file() && seen.insert(path.clone()) {
                let table = read_table(&path).unwrap_or_default();
                out.push(ConfigFile { path, table });
                // Cargo reads `config.toml` when both exist.
                break;
            }
        }
    };
    for dir in start.ancestors() {
        push(&dir.join(".cargo"), &mut out);
    }
    if let Some(home) = cargo_home {
        push(home, &mut out);
    }
    out
}

/// The engine root of the first non-workspace path dependency, absolute and normalized.
fn path_engine_root(pin: &EnginePin, project: &Path) -> Option<PathBuf> {
    let text = pin
        .sites
        .iter()
        .find(|site| site.source != DepSource::Workspace)
        .filter(|site| matches!(site.source, DepSource::Path(_)))
        .and_then(|site| site.engine_source_text(project))?;
    let root = text.strip_prefix("path:")?;
    Some(PathBuf::from(normalize_text(
        &project.join(root).to_string_lossy(),
    )))
}

/// `target` written relative to `base` (both absolute and normalized), with `/` separators;
/// `target` itself when they share no root.
fn relative_to(base: &Path, target: &Path) -> String {
    let base: Vec<_> = base.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    if base.first() != target_parts.first() {
        return target.to_string_lossy().replace('\\', "/");
    }
    let common = base.iter().zip(&target_parts).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = std::iter::repeat_n("..".to_owned(), base.len() - common).collect();
    parts.extend(
        target_parts[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// The manifests that hold engine dependency lines, with their binary flag and build script.
fn game_crates(project: &Path, pin: &EnginePin) -> Vec<GameCrate> {
    let files: BTreeSet<&str> = pin.sites.iter().map(|site| site.file.as_str()).collect();
    files
        .into_iter()
        .filter_map(|file| {
            let path = project.join(file);
            let manifest = read_table(&path)?;
            let dir = path.parent().unwrap_or(project);
            let binary = dir.join("src").join("main.rs").is_file() || manifest.contains_key("bin");
            let script = match manifest.get("package").and_then(|p| p.get("build")) {
                Some(toml::Value::String(script)) => Some(dir.join(script)),
                Some(toml::Value::Boolean(false)) => None,
                _ => Some(dir.join("build.rs")),
            };
            let build_script = script.and_then(|path| std::fs::read_to_string(path).ok());
            Some(GameCrate {
                file: file.to_owned(),
                manifest,
                binary,
                build_script,
            })
        })
        .collect()
}

/// The `project` section: one row per check.
pub(super) fn check_project(probe: &dyn Probe, files: &ProjectFiles) -> Vec<Check> {
    vec![
        check_patch_table(files),
        check_cxxflags_env(&files.configs),
        check_path_remap(&files.configs, probe.env("RUSTFLAGS").as_deref()),
        check_windows_stack(files),
        check_feature_sdks(probe, &enabled_features(&files.crates)),
        check_dev_opt_level(files.root_manifest.as_ref()),
    ]
}

/// A `[patch.crates-io]` entry's source, in the terms the comparison needs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchSource {
    /// `path = "…"`, made absolute against the project and normalized.
    Path(String),
    /// `git = "…"` and its `tag`, `branch` or `rev` value (empty when none is given).
    Git { url: String, reference: String },
    /// Anything else (a registry version).
    Other,
}

/// `path` lexically normalized (`.` dropped, `..` folded), with `/` separators.
fn normalize_text(path: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let absolute = path.starts_with('/');
    for part in Path::new(&path.replace('\\', "/")).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.last().is_some_and(|last| last != "..") {
                    out.pop();
                } else {
                    out.push("..".into());
                }
            }
            Component::Normal(name) => out.push(name.to_string_lossy().into_owned()),
            Component::RootDir => {}
            Component::Prefix(prefix) => out.push(prefix.as_os_str().to_string_lossy().into_owned()),
        }
    }
    let joined = out.join("/");
    if absolute { format!("/{joined}") } else { joined }
}

/// The `[patch.crates-io]` entry that patches `krate` (by key, or renamed with `package`).
fn patch_entry<'a>(root: &'a toml::Table, krate: &str) -> Option<&'a toml::Value> {
    let table = root.get("patch")?.get("crates-io")?.as_table()?;
    table.get(krate).or_else(|| {
        table
            .values()
            .find(|entry| entry.get("package").and_then(toml::Value::as_str) == Some(krate))
    })
}

/// The source of a `[patch.crates-io]` entry of the root manifest of `project`.
fn patch_source(entry: &toml::Value, project: &Path) -> PatchSource {
    if let Some(path) = entry.get("path").and_then(toml::Value::as_str) {
        return PatchSource::Path(normalize_text(&project.join(path).to_string_lossy()));
    }
    if let Some(url) = entry.get("git").and_then(toml::Value::as_str) {
        let reference = ["tag", "branch", "rev"]
            .iter()
            .find_map(|key| entry.get(*key).and_then(toml::Value::as_str))
            .unwrap_or_default();
        return PatchSource::Git {
            url: url.trim_end_matches('/').to_owned(),
            reference: reference.to_owned(),
        };
    }
    PatchSource::Other
}

/// The `tag`, `branch` or `rev` key a git dependency line uses (`rev` when the line does not say).
fn git_reference_key(files: &ProjectFiles, file: &str, krate: &str) -> &'static str {
    let entry = files
        .crates
        .iter()
        .find(|c| c.file == file)
        .and_then(|c| find_dependency(&c.manifest, krate));
    ["tag", "branch", "rev"]
        .into_iter()
        .find(|key| entry.is_some_and(|e| e.get(*key).is_some()))
        .unwrap_or("rev")
}

/// The dependency entry `krate` in any dependency table of `manifest` (plain, dev, build, target
/// and workspace tables).
fn find_dependency<'a>(manifest: &'a toml::Table, krate: &str) -> Option<&'a toml::Value> {
    dependency_tables(manifest).find_map(|table| table.get(krate))
}

/// Every dependency table of a manifest.
fn dependency_tables(manifest: &toml::Table) -> impl Iterator<Item = &toml::Table> {
    const KEYS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let top = KEYS.into_iter().filter_map(|key| manifest.get(key)?.as_table());
    let workspace = manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table);
    let targets = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values())
        .flat_map(|target| {
            KEYS.into_iter()
                .filter_map(move |key| target.get(key)?.as_table())
        });
    top.chain(workspace).chain(targets)
}

/// `patch_table`: the root manifest patches the engine's `naga` and `wgpu-hal` from the same source
/// as the engine dependencies: `<engine>/vendor/<crate>` for a path engine (the copies that exist),
/// the same repository and reference for a git engine.
pub(super) fn check_patch_table(files: &ProjectFiles) -> Check {
    let name = "patch_table";
    let pin = match &files.pin {
        Ok(pin) => pin,
        Err(why) => {
            return Check::incomplete(
                S,
                name,
                "engine_dependency_unreadable",
                format!("the engine dependency lines could not be read ({why})"),
                "regia upgrade-project (it names the line it cannot read)",
            );
        }
    };
    let sources = pin.sources(&files.project);
    let Some(site) = pin.sites.iter().find(|site| site.source != DepSource::Workspace) else {
        return Check::info(
            S,
            name,
            "no_engine_dependency",
            "no Cargo.toml of the project depends on the engine",
        );
    };
    if sources.len() > 1 {
        return Check::problem(
            S,
            name,
            CheckStatus::Fail,
            "engine_sources_mixed",
            "the engine dependencies name more than one source, so no patch source matches them all",
            "regia upgrade-project --engine <path:DIR | git:URL#TAG> --write",
        );
    }
    let Some(root) = &files.root_manifest else {
        return Check::problem(
            S,
            name,
            CheckStatus::Fail,
            "patch_table_missing",
            "no readable Cargo.toml at the project root: Cargo applies [patch] only from the build root",
            UPGRADE_FIX,
        );
    };
    // The crates to patch and the line each needs.
    let wanted: Vec<(&str, PatchSource, String)> = match &site.source {
        DepSource::Path(_) => {
            let Some(engine) = &files.engine_root else {
                return Check::incomplete(
                    S,
                    name,
                    "engine_path_unresolved",
                    "the engine path could not be resolved, so the patch lines were not checked",
                    "point the engine dependency's `path` at an engine checkout",
                );
            };
            if files.vendor_copies.is_empty() {
                return Check::ok(
                    S,
                    name,
                    format!(
                        "{} has no vendor/ copies of naga or wgpu-hal to patch",
                        engine.display()
                    ),
                );
            }
            files
                .vendor_copies
                .iter()
                .map(|krate| {
                    let vendor = engine.join("vendor").join(krate);
                    let written = relative_to(&files.project, &vendor);
                    let line = format!("{krate} = {{ path = \"{written}\" }}");
                    let source = PatchSource::Path(normalize_text(&vendor.to_string_lossy()));
                    (*krate, source, line)
                })
                .collect()
        }
        DepSource::Git { url, reference } => {
            let key = git_reference_key(files, &site.file, &site.krate);
            ENGINE_PATCHES
                .iter()
                .map(|krate| {
                    let line = if reference.is_empty() {
                        format!("{krate} = {{ git = \"{url}\" }}")
                    } else {
                        format!("{krate} = {{ git = \"{url}\", {key} = \"{reference}\" }}")
                    };
                    let source = PatchSource::Git {
                        url: url.trim_end_matches('/').to_owned(),
                        reference: reference.clone(),
                    };
                    (*krate, source, line)
                })
                .collect()
        }
        DepSource::Registry { .. } => {
            return Check::info(
                S,
                name,
                "engine_from_registry",
                "the engine comes from a registry, which ships no vendor/ copies: the game builds upstream naga and wgpu-hal",
            );
        }
        DepSource::Workspace => unreachable!("workspace sites are filtered above"),
    };
    let mut missing = Vec::new();
    let mut differs = Vec::new();
    for (krate, want, line) in &wanted {
        match patch_entry(root, krate) {
            None => missing.push((*krate, line.as_str())),
            Some(entry) if patch_source(entry, &files.project) != *want => {
                differs.push((*krate, line.as_str()))
            }
            Some(_) => {}
        }
    }
    let lines = |list: &[(&str, &str)]| list.iter().map(|(_, line)| *line).collect::<Vec<_>>().join("\n");
    let names = |list: &[(&str, &str)]| {
        list.iter()
            .map(|(krate, _)| *krate)
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !differs.is_empty() {
        return Check::problem(
            S,
            name,
            CheckStatus::Fail,
            "patch_table_mismatch",
            format!(
                "the root [patch.crates-io] points {} at another source than the engine dependencies ({})",
                names(&differs),
                site.engine_source_text(&files.project).unwrap_or_default()
            ),
            format!(
                "in the root Cargo.toml, replace those lines under [patch.crates-io] with:\n{}",
                lines(&differs)
            ),
        );
    }
    if !missing.is_empty() {
        return Check::problem(
            S,
            name,
            CheckStatus::Fail,
            "patch_table_missing",
            format!(
                "the root Cargo.toml does not patch {}: the build takes the crates.io release instead of the engine's copy",
                names(&missing)
            ),
            format!(
                "{UPGRADE_FIX} (or add under [patch.crates-io] in the root Cargo.toml:\n{})",
                lines(&missing)
            ),
        );
    }
    let patched: Vec<&str> = wanted.iter().map(|(krate, _, _)| *krate).collect();
    Check::ok(
        S,
        name,
        format!("{} patched from the engine's source", patched.join(" and ")),
    )
}

/// The string value of an `[env]` entry: a string, or a table's `value`.
fn env_value(value: &toml::Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("value").and_then(toml::Value::as_str))
}

/// `cxxflags_env`: every engine `CXXFLAGS_<triple>` is set with the engine's value in the nearest
/// configuration file that sets it. A missing key warns (the cook may differ by host); another
/// value fails (the build overrides the engine's flags).
pub(super) fn check_cxxflags_env(configs: &[ConfigFile]) -> Check {
    let name = "cxxflags_env";
    let mut missing = Vec::new();
    let mut differs = Vec::new();
    let mut fixes = Vec::new();
    for (triple, value) in ENGINE_CXXFLAGS {
        let key = engine_cxxflags_key(triple);
        let found = configs.iter().find_map(|config| {
            config
                .table
                .get("env")
                .and_then(|env| env.get(&key))
                .map(|v| (config, env_value(v).unwrap_or_default()))
        });
        match found {
            None => missing.push(engine_cxxflags_line(triple, value)),
            Some((config, found)) if found != *value => {
                differs.push(format!(
                    "{key} = \"{found}\" in {} (the engine's value is \"{value}\")",
                    config.path.display()
                ));
                fixes.push(engine_cxxflags_line(triple, value));
            }
            Some(_) => {}
        }
    }
    if !differs.is_empty() {
        return Check::problem(
            S,
            name,
            CheckStatus::Fail,
            "cxxflags_differs",
            differs.join("; "),
            format!(
                "set these lines in the [env] table of .cargo/config.toml:\n{}",
                fixes.join("\n")
            ),
        );
    }
    if !missing.is_empty() {
        return Check::problem(
            S,
            name,
            CheckStatus::Warn,
            "cxxflags_missing",
            format!(
                "{} of {} engine CXXFLAGS lines are not set: the cook's C++ may build with contraction or without astcenc's invariance, and cook other bytes on another host",
                missing.len(),
                ENGINE_CXXFLAGS.len()
            ),
            format!(
                "{UPGRADE_FIX} (or add to the [env] table of .cargo/config.toml:\n{})",
                missing.join("\n")
            ),
        );
    }
    Check::ok(
        S,
        name,
        format!("all {} engine CXXFLAGS lines set", ENGINE_CXXFLAGS.len()),
    )
}

/// Whether any string anywhere in `value` contains `needle`.
fn any_string(value: &toml::Value, needle: &dyn Fn(&str) -> bool) -> bool {
    match value {
        toml::Value::String(text) => needle(text),
        toml::Value::Array(items) => items.iter().any(|item| any_string(item, needle)),
        toml::Value::Table(table) => table.values().any(|item| any_string(item, needle)),
        _ => false,
    }
}

/// Whether any rustflags or link argument of the configuration matches `needle` (`build` and
/// `target` tables).
fn config_has(configs: &[ConfigFile], needle: &dyn Fn(&str) -> bool) -> Option<PathBuf> {
    configs
        .iter()
        .find(|config| {
            ["build", "target"]
                .iter()
                .filter_map(|key| config.table.get(*key))
                .any(|value| any_string(value, needle))
        })
        .map(|config| config.path.clone())
}

/// `path_remap`: some `--remap-path-prefix` rustflag in the configuration or in `RUSTFLAGS`, so a
/// shipped binary's panic locations do not name the build machine's directories.
pub(super) fn check_path_remap(configs: &[ConfigFile], rustflags: Option<&str>) -> Check {
    let name = "path_remap";
    let needle = |text: &str| text.contains("--remap-path-prefix");
    if let Some(path) = config_has(configs, &needle) {
        return Check::ok(S, name, format!("--remap-path-prefix set in {}", path.display()));
    }
    if rustflags.is_some_and(needle) {
        return Check::ok(S, name, "--remap-path-prefix set in RUSTFLAGS");
    }
    Check::problem(
        S,
        name,
        CheckStatus::Warn,
        "path_remap_missing",
        "no --remap-path-prefix rustflag: a shipped binary's panic messages carry this machine's directories (the account name among them)",
        UPGRADE_FIX,
    )
}

/// Whether text sets a Windows main-thread stack: the template build script's
/// `main_stack_link_arg`, or a `/STACK:` (MSVC) or `--stack` (GNU) link argument.
fn sets_stack(text: &str) -> bool {
    text.contains("main_stack_link_arg") || text.contains("/STACK:") || text.contains("--stack")
}

/// `windows_stack`: a game binary's build script, or the configuration, sets the 8 MiB Windows
/// main-thread stack the engine's start-up needs (the Windows default is 1 MiB). Checked on every
/// host: the setting lives in the project, wherever it is built from.
pub(super) fn check_windows_stack(files: &ProjectFiles) -> Check {
    let name = "windows_stack";
    let binaries: Vec<&GameCrate> = files.crates.iter().filter(|c| c.binary).collect();
    if binaries.is_empty() {
        return Check::info(
            S,
            name,
            "no_game_binary",
            "no binary crate of the project depends on the engine",
        );
    }
    if let Some(path) = config_has(&files.configs, &sets_stack) {
        return Check::ok(
            S,
            name,
            format!("the main-thread stack is set in {}", path.display()),
        );
    }
    let without: Vec<&str> = binaries
        .iter()
        .filter(|c| !c.build_script.as_deref().is_some_and(sets_stack))
        .map(|c| c.file.as_str())
        .collect();
    if without.is_empty() {
        return Check::ok(
            S,
            name,
            "the game binary's build script sets the main-thread stack",
        );
    }
    Check::problem(
        S,
        name,
        CheckStatus::Warn,
        "windows_stack_missing",
        format!(
            "{} build(s) on Windows with the default 1 MiB main-thread stack, which the engine's start-up overflows",
            without.join(", ")
        ),
        WINDOWS_STACK_FIX,
    )
}

/// The `windows_stack` fix: the upgrade (which refreshes a template launcher's build script), or
/// the build-script lines for a game's own script. `CARGO_CFG_TARGET_OS` gates them because
/// `--stack` is a PE linker option that ELF and Mach-O linkers reject.
const WINDOWS_STACK_FIX: &str = concat!(
    "regia upgrade-project --write (a template launcher's build.rs), or add to fn main() of the binary crate's build.rs:\n",
    "if std::env::var(\"CARGO_CFG_TARGET_OS\").as_deref() == Ok(\"windows\") {\n",
    "    match std::env::var(\"CARGO_CFG_TARGET_ENV\").as_deref() {\n",
    "        Ok(\"msvc\") => println!(\"cargo:rustc-link-arg-bins=/STACK:8388608\"),\n",
    "        Ok(\"gnu\") => println!(\"cargo:rustc-link-arg-bins=-Wl,--stack,8388608\"),\n",
    "        _ => {}\n",
    "    }\n",
    "}",
);

/// An engine feature that builds against an SDK or tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SdkFeature {
    /// DLSS (`regia/dlss`, `regia_dlss/sdk`).
    Dlss,
    /// XeSS (`regia/xess`, `regia_xess/sdk`).
    Xess,
    /// The real Steamworks backend (`regia/steamworks`, `regia_steam/steamworks`).
    Steamworks,
    /// The x86 AV1 assembly (`regia/media-codecs-asm`).
    MediaCodecsAsm,
}

impl SdkFeature {
    /// The feature as the manifest writes it.
    fn label(self) -> &'static str {
        match self {
            Self::Dlss => "dlss",
            Self::Xess => "xess",
            Self::Steamworks => "steamworks",
            Self::MediaCodecsAsm => "media-codecs-asm",
        }
    }

    /// The feature `feature` of engine crate `krate` turns on, if it needs an SDK.
    fn of(krate: &str, feature: &str) -> Option<Self> {
        match (krate, feature) {
            ("regia", "dlss") | ("regia_dlss", "sdk") => Some(Self::Dlss),
            ("regia", "xess") | ("regia_xess", "sdk") => Some(Self::Xess),
            ("regia" | "regia_steam", "steamworks") => Some(Self::Steamworks),
            ("regia", "media-codecs-asm") => Some(Self::MediaCodecsAsm),
            _ => None,
        }
    }
}

/// The engine crates whose features `feature_sdks` reads.
const FEATURE_CRATES: [&str; 4] = ["regia", "regia_steam", "regia_dlss", "regia_xess"];

/// The SDK features the project's manifests turn on: `features = [...]` on an engine dependency,
/// and `"<crate>/<feature>"` (or `<crate>?/<feature>`) entries of the crates' own `[features]`.
pub(super) fn enabled_features(crates: &[GameCrate]) -> BTreeSet<SdkFeature> {
    let mut out = BTreeSet::new();
    for game in crates {
        for table in dependency_tables(&game.manifest) {
            for krate in FEATURE_CRATES {
                let Some(features) = table
                    .get(krate)
                    .and_then(|d| d.get("features"))
                    .and_then(toml::Value::as_array)
                else {
                    continue;
                };
                out.extend(
                    features
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .filter_map(|f| SdkFeature::of(krate, f)),
                );
            }
        }
        let own = game.manifest.get("features").and_then(toml::Value::as_table);
        for list in own
            .into_iter()
            .flat_map(|t| t.values())
            .filter_map(toml::Value::as_array)
        {
            for item in list.iter().filter_map(toml::Value::as_str) {
                if let Some((krate, feature)) = item.split_once('/') {
                    out.extend(SdkFeature::of(krate.trim_end_matches('?'), feature));
                }
            }
        }
    }
    out
}

/// `feature_sdks`: what each enabled SDK feature builds against is on this machine. Steamworks
/// without its SDK and the AV1 assembly without `nasm` fail to build (a failure); DLSS and XeSS
/// without theirs build a stub that reports the upscaler unavailable at run time (a warning).
pub(super) fn check_feature_sdks(probe: &dyn Probe, features: &BTreeSet<SdkFeature>) -> Check {
    let name = "feature_sdks";
    if features.is_empty() {
        return Check::ok(S, name, "no engine feature that needs an SDK is enabled");
    }
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    let mut fixes = Vec::new();
    let unset = |key: &str| probe.env(key).is_none_or(|v| v.trim().is_empty());
    for feature in features {
        let label = feature.label();
        match feature {
            SdkFeature::Steamworks if unset("STEAM_SDK_LOCATION") => {
                fails.push(format!("`{label}` needs STEAM_SDK_LOCATION (not set)"));
                fixes.push("export STEAM_SDK_LOCATION=<Steamworks SDK directory, the one holding redistributable_bin>".to_owned());
            }
            SdkFeature::MediaCodecsAsm if probe.output("nasm", &["--version"]).is_none() => {
                fails.push(format!("`{label}` needs nasm on PATH (not found)"));
                fixes.push("install nasm (a package of every Linux distribution; `winget install nasm` on Windows, `brew install nasm` on macOS)".to_owned());
            }
            SdkFeature::Dlss => {
                for key in ["DLSS_SDK", "VULKAN_SDK"] {
                    if unset(key) {
                        warns.push(format!(
                            "`{label}` needs {key} (not set; the build links the stub)"
                        ));
                        fixes.push(format!(
                            "export {key}=<the {} directory>",
                            if key == "DLSS_SDK" {
                                "DLSS SDK"
                            } else {
                                "Vulkan SDK"
                            }
                        ));
                    }
                }
            }
            SdkFeature::Xess if unset("XESS_SDK") => {
                warns.push(format!(
                    "`{label}` needs XESS_SDK (not set; the build links the stub)"
                ));
                fixes.push("export XESS_SDK=<the XeSS SDK directory>".to_owned());
            }
            _ => {}
        }
    }
    let mut problems = fails.clone();
    problems.extend(warns.iter().cloned());
    let status = if !fails.is_empty() {
        CheckStatus::Fail
    } else if !warns.is_empty() {
        CheckStatus::Warn
    } else {
        let labels: Vec<&str> = features.iter().map(|f| f.label()).collect();
        return Check::ok(S, name, format!("the SDKs of {} are set", labels.join(", ")));
    };
    Check::problem(
        S,
        name,
        status,
        "feature_sdk_missing",
        problems.join("; "),
        fixes.join("\n"),
    )
}

/// `dev_opt_level`: the root manifest optimizes dependencies in dev builds
/// (`[profile.dev.package."*"] opt-level`), or a debug game runs far below frame rate. Information
/// only: the game builds and runs either way.
pub(super) fn check_dev_opt_level(root: Option<&toml::Table>) -> Check {
    let name = "dev_opt_level";
    let level = root
        .and_then(|r| r.get("profile"))
        .and_then(|p| p.get("dev"))
        .and_then(|d| d.get("package"))
        .and_then(|p| p.get("*"))
        .and_then(|star| star.get("opt-level"));
    match level {
        Some(level) => Check::ok(
            S,
            name,
            format!("dependencies build at opt-level {level} in dev builds"),
        ),
        None => {
            let mut check = Check::info(
                S,
                name,
                "dev_opt_level_unset",
                "dependencies build unoptimized in dev builds: a debug game runs well below frame rate",
            );
            check.fix =
                Some("add to the root Cargo.toml:\n[profile.dev.package.\"*\"]\nopt-level = 2".to_owned());
            check
        }
    }
}
