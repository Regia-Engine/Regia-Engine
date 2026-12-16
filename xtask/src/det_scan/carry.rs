// SPDX-License-Identifier: MPL-2.0
//! Per-target carry cache for the `det-scan` typed pass (ADR-15561).
//!
//! Each clean typed-pass target (`--lib` or `--bin <name>`) is keyed by a BLAKE3 digest of:
//! - the carry schema version and the running `xtask` binary bytes;
//! - the active `rustc -vV`, `cargo --version`, and `rust-toolchain.toml`;
//! - compiler-affecting environment variables (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `RUSTC*`,
//!   `CARGO_PROFILE_*`, `CARGO_TARGET_*_{RUSTFLAGS,LINKER}`, `CARGO_CFG_*`);
//! - workspace manifests and config (`Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`,
//!   `.cargo/config`, `docs/ci/lockstep-closure.toml`, plus the active in-memory closure rules);
//! - every file in the target package and every transitive local dependency package (resolved via
//!   `cargo metadata --offline --format-version 1`);
//! - dynamic inputs recorded during the clean run: workspace files referenced by THIR spans (such
//!   as `#[path = "..."]` or `include!` outside `src/`), plus `cargo:rerun-if-changed` paths and
//!   `cargo:rerun-if-env-changed` variables emitted by build scripts in the transitive local closure.
//!
//! Any missing, unreadable, truncated, unsealed, or mismatched cache fails closed and triggers a
//! fresh `cargo rustc` typed pass. Failing runs are never cached.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::Closure;

/// Schema version stored in `carry-v1.json`.
pub(super) const CARRY_SCHEMA_VERSION: u32 = 1;

/// Filename inside `<target>/det-scan-typed`.
pub(super) const CARRY_FILE_NAME: &str = "carry-v1.json";

/// Monotonic counter for unique atomic-write temporary filenames within a process.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolved local-package metadata extracted once from `cargo metadata`.
#[derive(Debug)]
pub(super) struct WorkspaceGraph {
    /// Base target directory reported by cargo.
    pub(super) target_directory: PathBuf,
    /// Map from canonical package directory to package id.
    dir_to_id: BTreeMap<PathBuf, String>,
    /// Local (path) packages keyed by package id.
    local_packages: BTreeMap<String, LocalPackage>,
    /// Normal and build dependency edges from `resolve.nodes` (package id -> dep package ids).
    edges: BTreeMap<String, Vec<String>>,
}

/// Metadata for one local (path) package in the workspace graph.
#[derive(Debug, Clone)]
pub(super) struct LocalPackage {
    /// Cargo package name.
    pub(super) name: String,
    /// Package directory (parent of `Cargo.toml`).
    pub(super) dir: PathBuf,
    /// Enabled default targets (`--lib` and default-enabled `--bin`s).
    pub(super) targets: Vec<super::typed::Target>,
}

/// On-disk carry store sealed with a BLAKE3 digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CarryStore {
    schema_version: u32,
    entries: BTreeMap<String, CarryEntry>,
    seal: String,
}

/// One recorded clean target pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CarryEntry {
    /// Static input key (schema, binary, toolchain, env, workspace config, transitive local crates).
    pub(super) key: String,
    /// Bodies linted in the clean pass.
    pub(super) bodies: usize,
    /// Expressions linted in the clean pass.
    pub(super) expressions: usize,
    /// Function calls/uses linted in the clean pass.
    pub(super) calls: usize,
    /// Recorded file paths (absolute or root-relative) mapped to BLAKE3 hex or `"missing"`.
    pub(super) recorded_files: BTreeMap<String, String>,
    /// Recorded directory paths mapped to recursive content BLAKE3 hex or `"missing"`.
    pub(super) recorded_dirs: BTreeMap<String, String>,
    /// Recorded `rerun-if-env-changed` environment variable names mapped to their observed values.
    pub(super) recorded_env_vars: BTreeMap<String, Option<String>>,
}

/// Stateful per-run carry context shared across all closure targets.
pub(super) struct CarryContext {
    cache_path: PathBuf,
    global_digest: String,
    store: CarryStore,
    dirty: bool,
    pkg_hashes: BTreeMap<PathBuf, Option<String>>,
}

impl WorkspaceGraph {
    /// Runs `cargo metadata --offline --format-version 1` once for `root`.
    pub(super) fn load(root: &Path, target_override: Option<&Path>) -> Option<Self> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["metadata", "--offline", "--format-version", "1"])
            .current_dir(root)
            .stderr(Stdio::null());
        if root.join("Cargo.lock").is_file() {
            cmd.arg("--locked");
        }
        if let Some(dir) = target_override {
            cmd.env("CARGO_TARGET_DIR", dir);
        }
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let target_directory = target_override
            .map(Path::to_path_buf)
            .or_else(|| metadata["target_directory"].as_str().map(PathBuf::from))?;

        let mut dir_to_id = BTreeMap::new();
        let mut local_packages = BTreeMap::new();
        for pkg in metadata["packages"].as_array()? {
            if !pkg["source"].is_null() {
                continue;
            }
            let Some(id) = pkg["id"].as_str() else {
                continue;
            };
            let Some(name) = pkg["name"].as_str() else {
                continue;
            };
            let Some(manifest_str) = pkg["manifest_path"].as_str() else {
                continue;
            };
            let manifest = PathBuf::from(manifest_str);
            let Some(dir) = manifest.parent() else {
                continue;
            };
            let canonical_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            let targets = parse_package_targets(pkg);
            dir_to_id.insert(canonical_dir.clone(), id.to_owned());
            local_packages.insert(
                id.to_owned(),
                LocalPackage {
                    name: name.to_owned(),
                    dir: canonical_dir,
                    targets,
                },
            );
        }

        let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(nodes) = metadata["resolve"]["nodes"].as_array() {
            for node in nodes {
                let Some(id) = node["id"].as_str() else {
                    continue;
                };
                let mut deps = Vec::new();
                if let Some(node_deps) = node["deps"].as_array() {
                    for dep in node_deps {
                        let Some(dep_pkg) = dep["pkg"].as_str() else {
                            continue;
                        };
                        let include = dep["dep_kinds"].as_array().is_none_or(|kinds| {
                            kinds.is_empty()
                                || kinds
                                    .iter()
                                    .any(|k| k["kind"].is_null() || k["kind"].as_str() == Some("build"))
                        });
                        if include {
                            deps.push(dep_pkg.to_owned());
                        }
                    }
                } else if let Some(dep_ids) = node["dependencies"].as_array() {
                    for dep_id in dep_ids {
                        if let Some(s) = dep_id.as_str() {
                            deps.push(s.to_owned());
                        }
                    }
                }
                edges.insert(id.to_owned(), deps);
            }
        }

        Some(Self {
            target_directory,
            dir_to_id,
            local_packages,
            edges,
        })
    }

    /// Returns the local package metadata for a crate directory, if present in the graph.
    pub(super) fn package_at(&self, dir: &Path) -> Option<&LocalPackage> {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let id = self.dir_to_id.get(&canonical)?;
        self.local_packages.get(id)
    }

    /// Returns every transitive local (path) package reachable from the package at `dir` via
    /// normal and build dependencies, sorted by package directory.
    pub(super) fn transitive_local_packages(&self, dir: &Path) -> Option<Vec<&LocalPackage>> {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let root_id = self.dir_to_id.get(&canonical)?;
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(root_id.clone());
        queue.push_back(root_id.clone());

        while let Some(id) = queue.pop_front() {
            if let Some(deps) = self.edges.get(&id) {
                for dep_id in deps {
                    if visited.insert(dep_id.clone()) {
                        queue.push_back(dep_id.clone());
                    }
                }
            }
        }

        let mut out: Vec<&LocalPackage> = visited
            .iter()
            .filter_map(|id| self.local_packages.get(id))
            .collect();
        out.sort_by(|a, b| a.dir.cmp(&b.dir));
        Some(out)
    }
}

/// Extracts the library and default-enabled binaries from one `cargo metadata` package object.
fn parse_package_targets(package: &serde_json::Value) -> Vec<super::typed::Target> {
    let mut enabled = BTreeSet::new();
    let mut pending = vec!["default".to_owned()];
    while let Some(feature) = pending.pop() {
        if !enabled.insert(feature.clone()) {
            continue;
        }
        if let Some(children) = package["features"][&feature].as_array() {
            pending.extend(
                children
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    let mut out = Vec::new();
    let Some(targets) = package["targets"].as_array() else {
        return out;
    };
    for target in targets {
        let Some(kinds) = target["kind"].as_array() else {
            continue;
        };
        if kinds.iter().any(|kind| kind == "bin") {
            let bin_enabled = target["required-features"].as_array().is_none_or(|required| {
                required
                    .iter()
                    .all(|feature| feature.as_str().is_some_and(|feature| enabled.contains(feature)))
            });
            if bin_enabled && let Some(name) = target["name"].as_str() {
                out.push(super::typed::Target::Bin(name.to_owned()));
            }
        } else if kinds.iter().any(|kind| {
            matches!(
                kind.as_str(),
                Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
            )
        }) {
            out.push(super::typed::Target::Lib);
        }
    }
    out
}

/// Parameters identifying one typed-pass target for static key calculation.
pub(super) struct TargetKeyInput<'a> {
    /// Workspace root directory.
    pub(super) root: &'a Path,
    /// Base cargo target directory (skipped when hashing package trees).
    pub(super) base_target: &'a Path,
    /// Workspace-relative crate directory from the closure.
    pub(super) dir: &'a str,
    /// Cargo package name.
    pub(super) package_name: &'a str,
    /// Target within the package (`--lib` or `--bin`).
    pub(super) target: &'a super::typed::Target,
    /// Optional module-path filter when a closure entry covers only specific modules.
    pub(super) under: Option<&'a [String]>,
    /// All transitive local packages reachable from this package.
    pub(super) transitive_pkgs: &'a [&'a LocalPackage],
}

/// Dynamic inputs observed during a clean typed pass.
#[derive(Debug, Default)]
pub(super) struct RecordedInputs {
    /// Recorded file paths mapped to BLAKE3 hex or `"missing"`.
    pub(super) files: BTreeMap<String, String>,
    /// Recorded directory paths mapped to recursive content BLAKE3 hex or `"missing"`.
    pub(super) dirs: BTreeMap<String, String>,
    /// Recorded `rerun-if-env-changed` variable names mapped to their observed values.
    pub(super) env_vars: BTreeMap<String, Option<String>>,
}

impl CarryContext {
    /// Initializes a carry context for `root` and `typed_target`. Returns `None` if essential
    /// identity inputs (such as the running binary or toolchain version) cannot be read.
    pub(super) fn load(root: &Path, typed_target: &Path, closure: &Closure) -> Option<Self> {
        let global_digest = compute_global_digest(root, closure)?;
        let cache_path = typed_target.join(CARRY_FILE_NAME);
        let store = load_store(&cache_path).unwrap_or_else(empty_store);
        Some(Self {
            cache_path,
            global_digest,
            store,
            dirty: false,
            pkg_hashes: BTreeMap::new(),
        })
    }

    /// Computes the static key for one `(dir, target)` unit across all transitive local packages.
    pub(super) fn target_key(&mut self, input: &TargetKeyInput<'_>) -> Option<String> {
        let mut h = blake3::Hasher::new();
        hash_str(&mut h, "det-scan-typed-target-key-v1");
        hash_str(&mut h, &self.global_digest);
        hash_str(&mut h, input.dir);
        hash_str(&mut h, input.package_name);
        hash_str(&mut h, &input.target.label());
        match input.under {
            Some(paths) => {
                h.update(&[1]);
                let mut sorted: Vec<&str> = paths.iter().map(String::as_str).collect();
                sorted.sort_unstable();
                hash_usize(&mut h, sorted.len());
                for p in sorted {
                    hash_str(&mut h, p);
                }
            }
            None => {
                h.update(&[0]);
            }
        }
        let skip_target = input
            .base_target
            .canonicalize()
            .unwrap_or_else(|_| input.base_target.to_path_buf());
        hash_usize(&mut h, input.transitive_pkgs.len());
        for pkg in input.transitive_pkgs {
            let pkg_hash = self.package_hash(&pkg.dir, &skip_target)?;
            let rel_dir = path_key(input.root, &pkg.dir);
            hash_str(&mut h, &rel_dir);
            hash_str(&mut h, &pkg_hash);
        }
        Some(h.finalize().to_hex().to_string())
    }

    /// Checks whether `entry_id` has a valid, sealed carry entry whose static key and every
    /// recorded file, directory, and build-script environment variable still match disk.
    pub(super) fn lookup(&self, root: &Path, entry_id: &str, expected_key: &str) -> Option<&CarryEntry> {
        let entry = self.store.entries.get(entry_id)?;
        if entry.key != expected_key {
            return None;
        }
        if entry.bodies == 0 || entry.expressions == 0 {
            return None;
        }
        for (path_str, expected_hash) in &entry.recorded_files {
            let full = resolve_recorded_path(root, path_str);
            let actual = hash_file_or_missing(&full)?;
            if actual != *expected_hash {
                return None;
            }
        }
        for (dir_str, expected_hash) in &entry.recorded_dirs {
            let full = resolve_recorded_path(root, dir_str);
            let actual = hash_dir_or_missing(&full, None)?;
            if actual != *expected_hash {
                return None;
            }
        }
        for (var, expected_val) in &entry.recorded_env_vars {
            let actual = std::env::var(var).ok();
            if actual != *expected_val {
                return None;
            }
        }
        Some(entry)
    }

    /// Stores a newly verified clean target pass in memory (flushed on [`Self::save`]).
    pub(super) fn record(&mut self, entry_id: String, entry: CarryEntry) {
        self.store.entries.insert(entry_id, entry);
        self.dirty = true;
    }

    /// Atomically persists the sealed carry store when at least one entry was updated.
    pub(super) fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(seal) = compute_seal(self.store.schema_version, &self.store.entries) else {
            return;
        };
        self.store.seal = seal;
        let Ok(bytes) = serde_json::to_vec_pretty(&self.store) else {
            return;
        };
        if let Some(parent) = self.cache_path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        if write_file_atomic(&self.cache_path, &bytes).is_ok() {
            self.dirty = false;
        }
    }

    fn package_hash(&mut self, dir: &Path, skip_target: &Path) -> Option<String> {
        if let Some(cached) = self.pkg_hashes.get(dir) {
            return cached.clone();
        }
        let computed = hash_dir_or_missing(dir, Some(skip_target));
        self.pkg_hashes.insert(dir.to_path_buf(), computed.clone());
        computed
    }
}

/// Collects all dynamic inputs observed during a clean typed pass: THIR span files under `root`
/// (outside `typed_target`) plus `rerun-if-changed` / `rerun-if-env-changed` directives from
/// build scripts in `transitive_pkgs`.
pub(super) fn collect_recorded_inputs(
    root: &Path,
    canonical_root: &Path,
    typed_target: &Path,
    span_files: &BTreeSet<String>,
    transitive_pkgs: &[&LocalPackage],
) -> Option<RecordedInputs> {
    let canonical_typed = typed_target
        .canonicalize()
        .unwrap_or_else(|_| typed_target.to_path_buf());
    let mut recorded_files = BTreeMap::new();
    let mut recorded_dirs = BTreeMap::new();
    let mut recorded_env_vars = BTreeMap::new();

    // 1. Every file referenced in THIR spans that lives inside the workspace root (and not inside
    // the build target directory, whose outputs are tracked via build.rs + rerun-if-changed).
    for raw in span_files {
        let p = Path::new(raw);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        let canonical = full.canonicalize().unwrap_or_else(|_| full.clone());
        if canonical.starts_with(&canonical_typed) {
            continue;
        }
        if !canonical.starts_with(canonical_root) && !full.starts_with(root) {
            continue;
        }
        if full.is_file() {
            let key = path_key(root, &canonical);
            let digest = hash_file_or_missing(&full)?;
            recorded_files.insert(key, digest);
        }
    }

    // 2. Build-script rerun-if-changed and rerun-if-env-changed directives emitted under
    // `<typed_target>/debug/build/<pkg>-<hash>/output` for transitive local packages.
    let build_root = typed_target.join("debug").join("build");
    if build_root.is_dir()
        && let Ok(entries) = std::fs::read_dir(&build_root)
    {
        let mut by_name: BTreeMap<&str, &Path> = BTreeMap::new();
        for pkg in transitive_pkgs {
            by_name.insert(pkg.name.as_str(), pkg.dir.as_path());
        }
        let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        dirs.sort();
        for build_dir in dirs {
            let Some(folder_name) = build_dir.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            let Some((pkg_name, suffix)) = folder_name.rsplit_once('-') else {
                continue;
            };
            if suffix.len() != 16 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let Some(&manifest_dir) = by_name.get(pkg_name) else {
                continue;
            };
            let output_file = build_dir.join("output");
            let Ok(text) = std::fs::read_to_string(&output_file) else {
                continue;
            };
            for line in text.lines() {
                let directive = line
                    .strip_prefix("cargo::")
                    .or_else(|| line.strip_prefix("cargo:"));
                let Some(directive) = directive else {
                    continue;
                };
                if let Some(env_name) = directive.strip_prefix("rerun-if-env-changed=") {
                    let var = env_name.trim();
                    if var.is_empty() || var == "RUSTC_BOOTSTRAP" {
                        continue;
                    }
                    recorded_env_vars.insert(var.to_owned(), std::env::var(var).ok());
                } else if let Some(watched) = directive.strip_prefix("rerun-if-changed=") {
                    let watched = watched.trim();
                    if watched.is_empty() {
                        continue;
                    }
                    let watched_path = Path::new(watched);
                    let full = if watched_path.is_absolute() {
                        watched_path.to_path_buf()
                    } else {
                        manifest_dir.join(watched_path)
                    };
                    let norm_full = full.canonicalize().unwrap_or(full);
                    let key = path_key(root, &norm_full);
                    if norm_full.is_dir() {
                        let digest = hash_dir_or_missing(&norm_full, None)?;
                        recorded_dirs.insert(key, digest);
                    } else {
                        let digest = hash_file_or_missing(&norm_full)?;
                        recorded_files.insert(key, digest);
                    }
                }
            }
        }
    }

    Some(RecordedInputs {
        files: recorded_files,
        dirs: recorded_dirs,
        env_vars: recorded_env_vars,
    })
}

fn empty_store() -> CarryStore {
    CarryStore {
        schema_version: CARRY_SCHEMA_VERSION,
        entries: BTreeMap::new(),
        seal: String::new(),
    }
}

fn load_store(path: &Path) -> Option<CarryStore> {
    let bytes = std::fs::read(path).ok()?;
    let store: CarryStore = serde_json::from_slice(&bytes).ok()?;
    if store.schema_version != CARRY_SCHEMA_VERSION {
        return None;
    }
    let expected = compute_seal(store.schema_version, &store.entries)?;
    if store.seal != expected {
        return None;
    }
    Some(store)
}

fn compute_seal(schema_version: u32, entries: &BTreeMap<String, CarryEntry>) -> Option<String> {
    let payload = serde_json::to_vec(&(schema_version, entries)).ok()?;
    let mut h = blake3::Hasher::new();
    hash_str(&mut h, "det-scan-carry-seal-v1");
    h.update(&payload);
    Some(h.finalize().to_hex().to_string())
}

fn compute_global_digest(root: &Path, closure: &Closure) -> Option<String> {
    let mut h = blake3::Hasher::new();
    hash_str(&mut h, "det-scan-typed-global-v1");
    h.update(&CARRY_SCHEMA_VERSION.to_le_bytes());

    // Hash the running executable so any rule or parser edit invalidates the cache.
    let exe = std::env::current_exe().ok()?;
    let exe_hash = hash_file_or_missing(&exe)?;
    if exe_hash == "missing" {
        return None;
    }
    hash_str(&mut h, &exe_hash);

    // Toolchain version outputs.
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rustc_v = Command::new(rustc)
        .arg("-vV")
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    hash_bytes(&mut h, &rustc_v.stdout);

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let cargo_v = Command::new(cargo)
        .arg("--version")
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    hash_bytes(&mut h, &cargo_v.stdout);

    // Compiler-affecting environment variables (sorted, normalized key casing on Windows).
    let mut env_pairs: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let key = k.to_string_lossy();
        let norm = if cfg!(windows) {
            key.to_ascii_uppercase()
        } else {
            key.into_owned()
        };
        if is_build_affecting_env(&norm) {
            env_pairs.insert(norm, v.to_string_lossy().into_owned());
        }
    }
    hash_usize(&mut h, env_pairs.len());
    for (k, v) in &env_pairs {
        hash_str(&mut h, k);
        hash_str(&mut h, v);
    }

    // Workspace-level manifests, lockfile, toolchain pin, cargo config, rustc wrapper, closure file.
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config.toml",
        ".cargo/config",
        ".cargo/remap-rustc",
        ".cargo/remap-rustc.exe",
        super::CLOSURE,
    ] {
        hash_str(&mut h, rel);
        let digest = hash_file_or_missing(&root.join(rel))?;
        hash_str(&mut h, &digest);
    }

    // In-memory closure rules (covers callers that construct a Closure without writing the TOML).
    hash_str(&mut h, &closure.math_module);
    match &closure.math_provider {
        Some(p) => {
            h.update(&[1]);
            hash_str(&mut h, p);
        }
        None => {
            h.update(&[0]);
        }
    }
    let mut pins: Vec<(&str, &str, &str)> = closure
        .pin
        .iter()
        .map(|p| (p.path.as_str(), p.rule.as_str(), p.text.as_str()))
        .collect();
    pins.sort_unstable();
    hash_usize(&mut h, pins.len());
    for (path, rule, text) in pins {
        hash_str(&mut h, path);
        hash_str(&mut h, rule);
        hash_str(&mut h, text);
    }

    Some(h.finalize().to_hex().to_string())
}

fn is_build_affecting_env(name: &str) -> bool {
    matches!(
        name,
        "RUSTFLAGS"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "RUSTC"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "CARGO_BUILD_RUSTFLAGS"
            | "CARGO_BUILD_TARGET"
            | "CARGO_BUILD_RUSTC_WRAPPER"
            | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
    ) || name.starts_with("CARGO_PROFILE_")
        || name.starts_with("CARGO_CFG_")
        || (name.starts_with("CARGO_TARGET_") && (name.ends_with("_RUSTFLAGS") || name.ends_with("_LINKER")))
}

fn hash_str(h: &mut blake3::Hasher, s: &str) {
    hash_bytes(h, s.as_bytes());
}

fn hash_bytes(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn hash_usize(h: &mut blake3::Hasher, n: usize) {
    h.update(&(n as u64).to_le_bytes());
}

fn hash_file_or_missing(path: &Path) -> Option<String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some("missing".to_owned()),
        Err(_) => return None,
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        let mut h = blake3::Hasher::new();
        hash_str(&mut h, "symlink");
        hash_str(&mut h, &target.to_string_lossy());
        if let Ok(bytes) = std::fs::read(path) {
            hash_bytes(&mut h, &bytes);
        }
        return Some(h.finalize().to_hex().to_string());
    }
    if !meta.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

fn hash_dir_or_missing(dir: &Path, skip_target: Option<&Path>) -> Option<String> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some("missing".to_owned()),
        Err(_) => return None,
    };
    if !meta.is_dir() {
        return None;
    }
    let mut h = blake3::Hasher::new();
    hash_str(&mut h, "dir-v1");
    walk_hash_dir(dir, dir, skip_target, &mut h)?;
    Some(h.finalize().to_hex().to_string())
}

fn walk_hash_dir(base: &Path, dir: &Path, skip_target: Option<&Path>, h: &mut blake3::Hasher) -> Option<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.collect::<Result<Vec<_>, _>>().ok()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if meta.is_dir() {
            if name == "target" || name == ".git" {
                continue;
            }
            if let Some(skip) = skip_target {
                let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                if canon == skip {
                    continue;
                }
            }
            let rel = path.strip_prefix(base).ok()?.to_string_lossy().replace('\\', "/");
            hash_str(h, "D");
            hash_str(h, &rel);
            walk_hash_dir(base, &path, skip_target, h)?;
        } else {
            let rel = path.strip_prefix(base).ok()?.to_string_lossy().replace('\\', "/");
            hash_str(h, "F");
            hash_str(h, &rel);
            let digest = hash_file_or_missing(&path)?;
            hash_str(h, &digest);
        }
    }
    Some(())
}

fn path_key(root: &Path, path: &Path) -> String {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if let Ok(rel) = path
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(&canonical_root))
    {
        rel.to_string_lossy().replace('\\', "/")
    } else {
        path.to_string_lossy().replace('\\', "/")
    }
}

fn resolve_recorded_path(root: &Path, stored: &str) -> PathBuf {
    let p = Path::new(stored);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("carry");
    let tmp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            if cfg!(windows) {
                let _ = std::fs::remove_file(path);
                if std::fs::rename(&tmp, path).is_ok() {
                    return Ok(());
                }
            }
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}
