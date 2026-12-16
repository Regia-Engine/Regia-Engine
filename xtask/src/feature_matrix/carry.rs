// SPDX-License-Identifier: MPL-2.0
//! Conservative, content-addressed passes for individual feature matrix rows.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{Args, FeatureSet, expand_env};

const VERSION: u32 = 2;
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Passes {
    version: u32,
    rows: BTreeMap<String, Pass>,
    checksum: String,
}

impl Passes {
    fn digest(&self) -> Result<String> {
        let bytes = serde_json::to_vec(&(self.version, &self.rows))?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pass {
    key: String,
    revision: String,
}

pub(super) struct Carry {
    path: PathBuf,
    passes: Passes,
    revision: String,
}

impl Carry {
    pub(super) fn load(root: &Path, path: &Path) -> Self {
        let path = root.join(path);
        let passes = read_optional(&path)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Passes>(&bytes).ok())
            .filter(|p| {
                p.version == VERSION
                    && p.digest().is_ok_and(|digest| digest == p.checksum)
                    && p.rows.values().all(|p| {
                        p.key.len() == 64
                            && p.key.bytes().all(|c| c.is_ascii_hexdigit())
                            && (p.revision == "unversioned"
                                || (p.revision.len() == 40
                                    && p.revision.bytes().all(|c| c.is_ascii_hexdigit())))
                    })
            })
            .unwrap_or_else(|| Passes {
                version: VERSION,
                rows: BTreeMap::new(),
                checksum: String::new(),
            });
        let revision = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| text.trim().to_owned())
            .filter(|text| text.len() == 40 && text.bytes().all(|c| c.is_ascii_hexdigit()))
            .unwrap_or_else(|| "unversioned".into());
        Self {
            path,
            passes,
            revision,
        }
    }

    pub(super) fn matched(&self, name: &str, key: &str) -> Option<&str> {
        self.passes
            .rows
            .get(name)
            .filter(|p| p.key == key)
            .map(|p| p.revision.as_str())
    }

    pub(super) fn forget(&mut self, name: &str) -> Result<()> {
        if self.passes.rows.remove(name).is_some() {
            self.save()?;
        }
        Ok(())
    }

    pub(super) fn record(&mut self, name: &str, key: String) -> Result<()> {
        self.passes.rows.insert(
            name.to_owned(),
            Pass {
                key,
                revision: self.revision.clone(),
            },
        );
        self.save()
    }

    fn save(&mut self) -> Result<()> {
        self.passes.checksum = self.passes.digest()?;
        let bytes = serde_json::to_vec_pretty(&self.passes)?;
        atomic_write(&self.path, &bytes)
    }

    pub(super) fn key(
        &self,
        root: &Path,
        command_root: &Path,
        row: &FeatureSet,
        args: &Args,
        cargo: &OsStr,
    ) -> Result<String> {
        let env = effective_env(row, command_root);
        let mut inputs = Inputs {
            args: row.cargo_args(!args.check, args.jobs),
            env,
            tools: Vec::new(),
            files: BTreeSet::new(),
            packages: BTreeSet::new(),
            resolution: Vec::new(),
        };
        for name in [
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ] {
            if let Some(wrapper) = inputs.env.get(OsStr::new(name)) {
                wrapper_input(root, wrapper, &mut inputs.files)?;
            }
        }
        let compiler = inputs
            .env
            .get(OsStr::new("RUSTC"))
            .or_else(|| inputs.env.get(OsStr::new("CARGO_BUILD_RUSTC")))
            .map(OsString::as_os_str)
            .unwrap_or(OsStr::new("rustc"));
        let rustc = tool_output(command_root, &inputs.env, compiler, &["-vV"])?;
        let host = rustc
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .context("rustc host missing")?
            .to_owned();
        let target = config_inputs(root, &inputs.env, &host, &mut inputs.files)?;
        inputs.tools.push(rustc);
        inputs
            .tools
            .push(tool_output(command_root, &inputs.env, cargo, &["-vV"])?);
        if !args.check {
            inputs.tools.push(tool_output(
                command_root,
                &inputs.env,
                cargo,
                &["clippy", "--version"],
            )?);
        }
        for file in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain",
            "rust-toolchain.toml",
        ] {
            inputs.files.insert(root.join(file));
        }
        let mut metadata_args = vec![
            "metadata".to_owned(),
            "--locked".into(),
            "--format-version".into(),
            "1".into(),
            "--filter-platform".into(),
            target.clone(),
        ];
        feature_args(row, &mut metadata_args, true);
        let metadata: Metadata =
            serde_json::from_str(&output(command_root, &inputs.env, cargo, &metadata_args)?)?;
        ensure!(
            metadata.workspace_root.canonicalize()? == root,
            "metadata workspace root changed"
        );
        let mut selected = BTreeSet::new();
        // A build dependency or proc macro may have host-specific dependencies even when the row
        // targets another platform. Keep both trees so those host inputs cannot disappear.
        for platform in BTreeSet::from([target, host]) {
            let mut tree_args = vec![
                "tree".to_owned(),
                "--locked".into(),
                "--color".into(),
                "never".into(),
                "-p".into(),
                row.package.into(),
                "--target".into(),
                platform,
                "--prefix".into(),
                "none".into(),
                "--format".into(),
                "{p} {f}".into(),
                "--edges".into(),
                if row.all_targets {
                    "normal,build,dev"
                } else {
                    "normal,build"
                }
                .into(),
            ];
            feature_args(row, &mut tree_args, false);
            let tree = output(command_root, &inputs.env, cargo, &tree_args)?;
            for line in tree.lines() {
                if matches!(line.trim(), "[build-dependencies]" | "[dev-dependencies]") {
                    continue;
                }
                let mut words = line.split_whitespace();
                let name = words.next().context("empty dependency line")?;
                let version = words.next().context("missing dependency version")?;
                ensure!(version.starts_with('v'), "unknown cargo tree output");
                selected.insert((name.to_owned(), version[1..].to_owned()));
            }
            inputs.resolution.push(tree);
        }
        ensure!(
            selected.iter().any(|(name, _)| name == row.package),
            "missing root package"
        );
        for (name, version) in selected {
            let candidates: Vec<_> = metadata
                .packages
                .iter()
                .filter(|p| p.name == name && p.version == version)
                .collect();
            // Name and version are unambiguous for ordinary workspaces. Multiple sources of the
            // same pair need Cargo's unit graph to identify the file set safely.
            ensure!(
                candidates.len() == 1,
                "ambiguous or missing package {name} {version}"
            );
            let package = candidates[0];
            if package.source.is_none() {
                let dir = package
                    .manifest_path
                    .parent()
                    .context("manifest parent missing")?
                    .canonicalize()?;
                ensure!(dir.starts_with(root), "local dependency outside workspace");
                let carry_inside = self.path.strip_prefix(&dir).ok();
                ensure!(
                    carry_inside
                        .is_none_or(|p| p.components().next().is_some_and(|c| c.as_os_str() == "target")),
                    "carry file is inside a package input directory; put it under target/"
                );
                inputs.packages.insert(dir);
            }
        }
        // The OIDN check stub is an explicit build input outside the package dependency tree.
        for (name, value) in row.env {
            if env_key((*name).into()).as_os_str() == OsStr::new(super::OIDN_STUB_ENV.0) {
                let dir = PathBuf::from(expand_env(value, command_root)).canonicalize()?;
                ensure!(dir.starts_with(root), "OIDN stub outside workspace");
                inputs.packages.insert(dir);
            }
        }
        fingerprint(&inputs)
    }
}

#[derive(Deserialize)]
struct Metadata {
    workspace_root: PathBuf,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    manifest_path: PathBuf,
    source: Option<String>,
}

fn feature_args(row: &FeatureSet, args: &mut Vec<String>, qualified: bool) {
    if row.no_default {
        args.push("--no-default-features".into());
    }
    if !row.features.is_empty() {
        args.push("--features".into());
        args.push(
            row.features
                .iter()
                .map(|f| {
                    if qualified {
                        format!("{}/{f}", row.package)
                    } else {
                        (*f).to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(","),
        );
    }
}

fn effective_env(row: &FeatureSet, root: &Path) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<_, _> = std::env::vars_os()
        .map(|(key, value)| (env_key(key), value))
        .collect();
    for (key, value) in row.env {
        env.insert(env_key((*key).into()), expand_env(value, root).into());
    }
    env
}

fn env_key(key: OsString) -> OsString {
    // Cargo's ASCII environment names are case-insensitive on Windows. Normalize them before
    // applying row overrides so an inherited `Path` cannot shadow an explicit `PATH`.
    #[cfg(windows)]
    if let Some(text) = key.to_str() {
        return text.to_ascii_uppercase().into();
    }
    key
}

fn output(root: &Path, env: &BTreeMap<OsString, OsString>, cargo: &OsStr, args: &[String]) -> Result<String> {
    let out = Command::new(cargo)
        .current_dir(root)
        .env_clear()
        .envs(env)
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "input query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).context("input query returned invalid UTF-8")
}

fn tool_output(
    root: &Path,
    env: &BTreeMap<OsString, OsString>,
    tool: &OsStr,
    args: &[&str],
) -> Result<String> {
    output(
        root,
        env,
        tool,
        &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
    )
}

fn config_inputs(
    root: &Path,
    env: &BTreeMap<OsString, OsString>,
    host: &str,
    files: &mut BTreeSet<PathBuf>,
) -> Result<String> {
    let home = env
        .get(OsStr::new("CARGO_HOME"))
        .map(PathBuf::from)
        .or_else(|| {
            env.get(OsStr::new(if cfg!(windows) { "USERPROFILE" } else { "HOME" }))
                .map(|h| PathBuf::from(h).join(".cargo"))
        })
        .context("Cargo home missing")?;
    let home = if home.is_absolute() { home } else { root.join(home) };
    let mut directories = vec![home];
    directories.extend(
        root.ancestors()
            .map(|p| p.join(".cargo"))
            .collect::<Vec<_>>()
            .into_iter()
            .rev(),
    );
    let mut target = host.to_owned();
    for dir in directories {
        let legacy = read_optional(&dir.join("config"))?.is_some();
        for name in ["config", "config.toml"] {
            let path = dir.join(name);
            files.insert(path.clone());
            if legacy && name == "config.toml" {
                continue;
            }
            if let Some(bytes) = read_optional(&path)? {
                let config: toml::Value = toml::from_str(std::str::from_utf8(&bytes)?)?;
                ensure!(
                    config.get("include").is_none(),
                    "Cargo config includes need a full config graph"
                );
                if let Some(config_env) = config.get("env") {
                    for name in [
                        "RUSTC",
                        "RUSTC_WRAPPER",
                        "RUSTC_WORKSPACE_WRAPPER",
                        "CARGO_BUILD_TARGET",
                        "CARGO_BUILD_RUSTC",
                    ] {
                        ensure!(
                            config_env.get(name).is_none(),
                            "compiler/target override in config env"
                        );
                    }
                }
                if let Some(build) = config.get("build") {
                    ensure!(build.get("rustc").is_none(), "custom compiler in Cargo config");
                    for name in ["rustc-wrapper", "rustc-workspace-wrapper"] {
                        if let Some(wrapper) = build.get(name) {
                            let wrapper = wrapper.as_str().context("invalid compiler wrapper")?;
                            ensure!(
                                dir == root.join(".cargo") || Path::new(wrapper).is_absolute(),
                                "relative compiler wrapper in ancestor config"
                            );
                            wrapper_input(root, OsStr::new(wrapper), files)?;
                        }
                    }
                    if let Some(value) = build.get("target") {
                        target = value
                            .as_str()
                            .context("multiple/custom build targets")?
                            .to_owned();
                    }
                }
            }
        }
    }
    if let Some(value) = env.get(OsStr::new("CARGO_BUILD_TARGET")) {
        target = value.to_str().context("target is not UTF-8")?.to_owned();
    }
    ensure!(
        !target.contains(['/', '\\', '.', ' ']),
        "custom or ambiguous target"
    );
    // Workspace wrappers and stubs are executable build inputs, not merely config text.
    let config_dir = root.join(".cargo");
    if config_dir.is_dir() {
        collect_files(&config_dir, files)?;
    }
    Ok(target)
}

fn wrapper_input(root: &Path, wrapper: &OsStr, files: &mut BTreeSet<PathBuf>) -> Result<()> {
    if wrapper.is_empty() {
        return Ok(());
    }
    let path = root.join(wrapper);
    let path = path.canonicalize().context("cannot resolve compiler wrapper")?;
    ensure!(path.starts_with(root), "compiler wrapper outside workspace");
    files.insert(path);
    Ok(())
}

struct Inputs {
    args: Vec<String>,
    env: BTreeMap<OsString, OsString>,
    tools: Vec<String>,
    files: BTreeSet<PathBuf>,
    packages: BTreeSet<PathBuf>,
    resolution: Vec<String>,
}

fn field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn fingerprint(inputs: &Inputs) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    field(&mut hash, &VERSION.to_le_bytes());
    for strings in [&inputs.args, &inputs.tools, &inputs.resolution] {
        field(&mut hash, &(strings.len() as u64).to_le_bytes());
        for string in strings {
            field(&mut hash, string.as_bytes());
        }
    }
    field(&mut hash, &(inputs.env.len() as u64).to_le_bytes());
    for (key, value) in &inputs.env {
        field(&mut hash, key.as_encoded_bytes());
        field(&mut hash, value.as_encoded_bytes());
    }
    let mut files = inputs.files.clone();
    for dir in &inputs.packages {
        collect_files(dir, &mut files)?;
    }
    for path in files {
        field(&mut hash, path.as_os_str().as_encoded_bytes());
        match read_optional(&path)? {
            Some(bytes) => {
                field(&mut hash, b"file");
                field(&mut hash, &bytes);
            }
            None => {
                field(&mut hash, b"absent");
            }
        }
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn collect_files(dir: &Path, files: &mut BTreeSet<PathBuf>) -> Result<()> {
    collect_files_inner(dir, &dir.join("target"), files)
}

fn collect_files_inner(dir: &Path, excluded: &Path, files: &mut BTreeSet<PathBuf>) -> Result<()> {
    ensure!(
        !fs::symlink_metadata(dir)?.file_type().is_symlink(),
        "symlink directory"
    );
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        ensure!(!kind.is_symlink(), "symlink input: {}", entry.path().display());
        if kind.is_dir() {
            if entry.path() != excluded {
                collect_files_inner(&entry.path(), excluded, files)?;
            }
        } else if kind.is_file() {
            files.insert(entry.path());
        } else {
            bail!("special input file: {}", entry.path().display());
        }
    }
    Ok(())
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "not a regular input: {}",
                path.display()
            );
            let mut bytes = Vec::new();
            fs::File::open(path)?.read_to_end(&mut bytes)?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("carry parent missing")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".feature-carry-{}-{}.tmp",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::TempDir;

    fn inputs(root: &Path) -> Inputs {
        fs::create_dir_all(root.join("leaf")).expect("leaf");
        fs::create_dir_all(root.join("outside")).expect("outside");
        fs::write(root.join("leaf/build-input"), b"a").expect("leaf input");
        fs::write(root.join("outside/input"), b"a").expect("outside input");
        fs::write(root.join("Cargo.lock"), b"a").expect("lock");
        Inputs {
            args: vec!["check".into(), "--features".into(), "a".into()],
            env: BTreeMap::from([("FLAG".into(), "a".into())]),
            tools: vec!["rustc version a".into()],
            files: BTreeSet::from([root.join("Cargo.lock")]),
            packages: BTreeSet::from([root.join("leaf")]),
            resolution: vec!["leaf a".into()],
        }
    }

    #[test]
    fn key_is_stable_and_every_semantic_input_invalidates_it() {
        let temp = TempDir::new("feature-carry-key");
        let root = temp.path();
        let mut inputs = inputs(root);
        let key = fingerprint(&inputs).expect("key");
        assert_eq!(fingerprint(&inputs).expect("same tree"), key);
        fs::write(root.join("outside/input"), b"b").expect("outside edit");
        assert_eq!(fingerprint(&inputs).expect("outside"), key);
        fs::create_dir_all(root.join("leaf/target")).expect("target");
        fs::write(root.join("leaf/target/artifact"), b"b").expect("artifact");
        assert_eq!(fingerprint(&inputs).expect("target"), key);
        fs::create_dir_all(root.join("leaf/src/target")).expect("source module named target");
        fs::write(root.join("leaf/src/target/mod.rs"), b"a").expect("nested source");
        assert_ne!(fingerprint(&inputs).expect("nested target is source"), key);
        fs::remove_dir_all(root.join("leaf/src")).expect("restore source tree");
        for file in ["leaf/build-input", "Cargo.lock"] {
            fs::write(root.join(file), b"b").expect("one byte edit");
            assert_ne!(fingerprint(&inputs).expect("changed file"), key, "{file}");
            fs::write(root.join(file), b"a").expect("restore");
        }
        inputs.env.insert("FLAG".into(), "b".into());
        assert_ne!(fingerprint(&inputs).expect("environment"), key);
        inputs.env.insert("FLAG".into(), "a".into());
        inputs.args[2] = "b".into();
        assert_ne!(fingerprint(&inputs).expect("arguments"), key);
        inputs.args[2] = "a".into();
        inputs.tools[0] = "rustc version b".into();
        assert_ne!(fingerprint(&inputs).expect("compiler"), key);
        inputs.tools[0] = "rustc version a".into();
        fs::rename(root.join("leaf/build-input"), root.join("leaf/renamed")).expect("rename");
        assert_ne!(fingerprint(&inputs).expect("rename"), key);
        fs::remove_file(root.join("leaf/renamed")).expect("delete");
        assert_ne!(fingerprint(&inputs).expect("delete"), key);
    }

    #[test]
    fn pass_store_is_atomic_and_corrupt_unknown_or_unreadable_files_are_empty() {
        let temp = TempDir::new("feature-carry-store");
        let root = temp.path();
        let path = root.join("carry.json");
        let key = "a".repeat(64);
        let mut cache = Carry::load(root, &path);
        assert!(cache.matched("row", &key).is_none());
        cache.record("row", key.clone()).expect("record pass");
        assert!(Carry::load(root, &path).matched("row", &key).is_some());
        cache.record("second", key.clone()).expect("replace file");
        assert!(Carry::load(root, &path).matched("second", &key).is_some());
        let original = fs::read(&path).expect("valid store");
        let mut changed: serde_json::Value = serde_json::from_slice(&original).expect("parse store");
        changed["rows"]["second"]["key"] = "b".repeat(64).into();
        fs::write(&path, serde_json::to_vec(&changed).expect("serialize edited key")).expect("edit key");
        assert!(
            Carry::load(root, &path).passes.rows.is_empty(),
            "valid JSON with a changed key discards every pass"
        );
        let mut changed: serde_json::Value = serde_json::from_slice(&original).expect("parse store");
        changed["rows"]["second"]["revision"] = "0".repeat(40).into();
        fs::write(
            &path,
            serde_json::to_vec(&changed).expect("serialize edited revision"),
        )
        .expect("edit revision");
        assert!(Carry::load(root, &path).passes.rows.is_empty());
        fs::write(&path, original).expect("restore store");
        cache.forget("row").expect("remove pass");
        assert!(Carry::load(root, &path).matched("row", &key).is_none());
        assert_eq!(fs::read_dir(root).expect("directory").count(), 1);
        for text in [
            "not json",
            "{}",
            "{\"version\":999,\"rows\":{}}",
            "{\"version\":1,\"rows\":{\"r\":{\"key\":\"bad\",\"revision\":\"a\"}}}",
        ] {
            fs::write(&path, text).expect("corrupt file");
            assert!(Carry::load(root, &path).passes.rows.is_empty());
        }
        cache.passes.rows.get_mut("second").expect("stored pass").revision = "invalid".into();
        cache.save().expect("seal invalid revision");
        assert!(Carry::load(root, &path).passes.rows.is_empty());
        fs::remove_file(&path).expect("remove file");
        fs::create_dir(&path).expect("unreadable as file");
        assert!(Carry::load(root, &path).passes.rows.is_empty());
    }

    #[test]
    fn cargo_target_configuration_precedence_and_unsupported_overrides() {
        let temp = TempDir::new("feature-carry-config");
        let root = temp.path();
        fs::create_dir(root.join(".cargo")).expect("config directory");
        let env = BTreeMap::from([("CARGO_HOME".into(), root.join("home").into_os_string())]);
        let mut files = BTreeSet::new();
        fs::write(
            root.join(".cargo/config.toml"),
            "[build]\ntarget = 'x86_64-pc-windows-msvc'\n",
        )
        .expect("toml config");
        assert_eq!(
            config_inputs(root, &env, "host", &mut files).expect("configured target"),
            "x86_64-pc-windows-msvc"
        );
        fs::write(
            root.join(".cargo/config"),
            "[build]\ntarget = 'aarch64-apple-darwin'\n",
        )
        .expect("legacy config");
        assert_eq!(
            config_inputs(root, &env, "host", &mut files).expect("legacy wins"),
            "aarch64-apple-darwin"
        );
        let mut env_target = env.clone();
        env_target.insert("CARGO_BUILD_TARGET".into(), "aarch64-linux-android".into());
        assert_eq!(
            config_inputs(root, &env_target, "host", &mut files).expect("env wins"),
            "aarch64-linux-android"
        );
        fs::write(root.join(".cargo/config"), "[build]\nrustc = 'custom'\n").expect("custom compiler");
        assert!(config_inputs(root, &env, "host", &mut files).is_err());
        fs::write(root.join(".cargo/config"), "[build]\ntarget = ['a', 'b']\n").expect("multiple targets");
        assert!(config_inputs(root, &env, "host", &mut files).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn row_environment_overrides_windows_name_casing() {
        let row = super::super::set("env", "fixture", &[]).env(&[("Path", "carry-test-path")]);
        let env = effective_env(&row, Path::new("."));
        assert_eq!(
            env.get(OsStr::new("PATH")).and_then(|v| v.to_str()),
            Some("carry-test-path")
        );
        assert!(!env.contains_key(OsStr::new("Path")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inputs_fail_closed_without_following_them() {
        let temp = TempDir::new("feature-carry-link");
        let root = temp.path();
        let inputs = inputs(root);
        std::os::unix::fs::symlink(root.join("outside"), root.join("leaf/link")).expect("symlink");
        assert!(fingerprint(&inputs).is_err());
    }
}
