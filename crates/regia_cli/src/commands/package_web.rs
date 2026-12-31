// SPDX-License-Identifier: MPL-2.0
//! Browser game packaging: `regia package --target web` (alias `--platform web`).
//!
//! The development path is ADR-11302's asset-free bring-up package; the shipping path (spec 141
//! § 2, ADR-11454) adds the `web-release` build, the pinned `wasm-opt`, Brotli/gzip encodings,
//! the `regia.web_package/1` manifest, per-variant budgets, generated host header recipes and
//! resource checks. Every refusal happens before the published output changes: the package is
//! staged beside the output and swapped in only after every check passed. The tool-free logic
//! lives in `regia_cli::web_package`; this module runs the tools. `[web.page]` adds a cooked scene
//! to the package (page pack, ADR-17446).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use regia_asset::web::{WEB_SCENE_FILE, WEB_SCENE_PACK_DIR};
use regia_cli::web_package::{
    self as web, FileRecord, FileRole, Optimizer, Toolchain, Variant, VariantName, VariantState,
    WebPackageManifest,
};

use super::{Format, PackageArgs, Profile, copy_notices};
use crate::process;

#[path = "package_web/startup.rs"]
mod startup;

const TARGET: &str = "wasm32-unknown-unknown";

/// `wasm-opt` arguments of every optimized package: size, no debug info or names, and the wasm
/// features the pinned Rust toolchain's `wasm32-unknown-unknown` target emits by default.
pub(super) const WASM_OPT_ARGS: &[&str] = &[
    "-Oz",
    "--strip-debug",
    "--strip-producers",
    "--enable-bulk-memory",
    "--enable-bulk-memory-opt",
    "--enable-call-indirect-overlong",
    "--enable-mutable-globals",
    "--enable-nontrapping-float-to-int",
    "--enable-sign-ext",
    "--enable-reference-types",
    "--enable-multivalue",
];

/// What `--target web` builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// `--profile dev`: cargo `dev`, optimizer optional only with `--skip-wasm-opt`.
    Development,
    /// `--profile shipping`: cargo `web-release`, pinned optimizer and Brotli required.
    Shipping,
}

fn validate(args: &PackageArgs) -> Result<Mode> {
    let mode = match (args.profile_name.as_str(), args.profile) {
        ("dev", Profile::Dev) => Mode::Development,
        ("shipping", Profile::Shipping) => Mode::Shipping,
        _ => bail!(
            "web_profile_unsupported: browser packages take --profile dev or --profile shipping; \
             named [profiles] entries are not supported for the web yet"
        ),
    };
    if args.format.is_some_and(|format| format != Format::Dir) {
        bail!("web_format_unsupported: use --format dir");
    }
    if args.server
        || args.with_relay
        || args.steam
        || !args.abis.is_empty()
        || args.glibc.is_some()
        || args.pipeline_caches.is_some()
        || !args.pipeline_cache_references.is_empty()
        || !args.prepare_scenes.is_empty()
        || args.container.is_some()
        || args.sign
        || args.sign_dry_run
        || args.sim
        || args.device.is_some()
    {
        bail!("web_option_unsupported: native packaging options cannot be used with --target web");
    }
    if args.skip_wasm_opt && mode == Mode::Shipping {
        bail!(
            "web_optimizer_required: --skip-wasm-opt is for development packages; shipping runs the pinned wasm-opt"
        );
    }
    Ok(mode)
}

/// The external tools of a browser package. The real implementation runs processes; tests use a
/// fake that writes synthetic artifacts, so every refusal and check runs without a toolchain.
pub(super) trait WebTools {
    /// Root of the cargo workspace holding `project` (its `Cargo.lock` pins wasm-bindgen).
    fn workspace_root(&self, project: &Path) -> Result<PathBuf>;
    /// The wasm-bindgen version the workspace lock pins.
    fn locked_bindgen_version(&self, workspace: &Path) -> Result<String>;
    /// Writes licence notices, credits and the SBOM into the staged package.
    fn write_notices(&self, stage: &Path, project: &Path, no_engine_credit: bool) -> Result<()>;
    /// `rustc --version`.
    fn rustc_version(&self) -> String;
    /// `wasm-bindgen --version`.
    fn bindgen_version(&self) -> Result<String>;
    /// `wasm-opt --version`, or `None` when no optimizer is installed.
    fn wasm_opt_version(&self) -> Option<String>;
    /// `brotli --version`, or `None` when no encoder is installed.
    fn brotli_version(&self) -> Option<String>;
    /// `cargo tree` of the game's wasm normal dependencies (`{p}|{f}` lines, depth prefix).
    fn cargo_tree(&self, project: &Path, package: &str) -> Result<String>;
    /// Builds the cdylib and returns the `.wasm` path.
    fn cargo_build(
        &self,
        project: &Path,
        workspace: &Path,
        package: &str,
        name: &str,
        cargo_profile: &str,
        maximum_memory: u64,
    ) -> Result<PathBuf>;
    /// `wasm-bindgen --target web --out-name game` into `out_dir`.
    fn bindgen(&self, wasm: &Path, out_dir: &Path) -> Result<()>;
    /// `wasm-opt <args> input -o output`.
    fn wasm_opt(&self, input: &Path, output: &Path, args: &[&str]) -> Result<()>;
    /// Starts the staged entry in a real browser; returns the diagnostic report.
    fn browser_smoke(&self, stage: &Path, scratch: &Path) -> Result<String>;
    /// Brotli quality 11 of `input` written to `output`.
    fn brotli(&self, input: &Path, output: &Path) -> Result<()>;
}

/// Tools from `PATH`, or `REGIA_WASM_BINDGEN`, `REGIA_WASM_OPT` and `REGIA_BROTLI`.
/// Target directory cargo builds into when invoked with cwd `project`: a relative
/// `CARGO_TARGET_DIR` is resolved against `project` (matching cargo), an absolute value replaces
/// it, and unset defaults to `workspace/target`.
fn resolved_web_target_dir(project: &Path, workspace: &Path) -> PathBuf {
    match regia_core::brand::env_var_os("CARGO_TARGET_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => project.join(dir),
        None => workspace.join("target"),
    }
}

pub(super) struct RealTools;

fn tool(var: &str, default: &str) -> std::ffi::OsString {
    std::env::var_os(var).unwrap_or_else(|| default.into())
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_owned()
}

impl WebTools for RealTools {
    fn workspace_root(&self, project: &Path) -> Result<PathBuf> {
        super::cargo_workspace_root(project)
    }

    fn locked_bindgen_version(&self, workspace: &Path) -> Result<String> {
        locked_bindgen_version(workspace)
    }

    fn write_notices(&self, stage: &Path, project: &Path, no_engine_credit: bool) -> Result<()> {
        copy_notices(stage, project, &[TARGET.to_owned()], no_engine_credit)
    }

    fn rustc_version(&self) -> String {
        process::try_output(regia_core::program::command_at(tool("RUSTC", "rustc")).arg("--version"))
            .map(|v| first_line(&v))
            .unwrap_or_else(|| "unknown".to_owned())
    }

    fn bindgen_version(&self) -> Result<String> {
        let (version, _) = process::output(
            regia_core::program::command_at(tool("REGIA_WASM_BINDGEN", "wasm-bindgen")).arg("--version"),
            "Provide matching wasm-bindgen via REGIA_WASM_BINDGEN",
        )?;
        Ok(first_line(&version))
    }

    fn wasm_opt_version(&self) -> Option<String> {
        process::try_output(
            regia_core::program::command_at(tool("REGIA_WASM_OPT", "wasm-opt")).arg("--version"),
        )
        .map(|v| first_line(&v))
    }

    fn brotli_version(&self) -> Option<String> {
        process::try_output(regia_core::program::command_at(tool("REGIA_BROTLI", "brotli")).arg("--version"))
            .map(|v| first_line(&v))
    }

    fn cargo_tree(&self, project: &Path, package: &str) -> Result<String> {
        let (tree, _) = process::output(
            regia_core::program::command_at(tool("CARGO", "cargo"))
                .current_dir(project)
                .args([
                    "tree",
                    "--color",
                    "never",
                    "--locked",
                    "--target",
                    TARGET,
                    "--package",
                    package,
                    "--edges",
                    "normal",
                    "--prefix",
                    "depth",
                    "--format",
                    "{p}|{f}",
                ]),
            "Cargo is required to inspect browser dependencies",
        )?;
        Ok(tree)
    }

    fn cargo_build(
        &self,
        project: &Path,
        workspace: &Path,
        package: &str,
        name: &str,
        cargo_profile: &str,
        maximum_memory: u64,
    ) -> Result<PathBuf> {
        let (home, cargo_home) = super::host_remap_roots();
        // Cargo joins a relative CARGO_TARGET_DIR onto its cwd (`project`), while unset uses
        // `workspace/target`.
        let target_dir = resolved_web_target_dir(project, workspace);
        let roots = RemapRoots {
            home: home.as_deref(),
            cargo_home: cargo_home.as_deref(),
            workspace,
            target_dir: &target_dir,
        };
        let shipping = cargo_profile == "web-release";
        let encoded_rustflags = if shipping {
            let inherited = env_rustflags(
                std::env::var_os("CARGO_ENCODED_RUSTFLAGS"),
                std::env::var_os("RUSTFLAGS"),
            )?;
            inherited.map(|flags| shipping_encoded_rustflags(flags, &roots))
        } else {
            None
        };
        let argv = cargo_build_args(
            package,
            cargo_profile,
            maximum_memory,
            shipping && encoded_rustflags.is_none(),
            &roots,
        );
        let mut command = regia_core::program::command_at(tool("CARGO", "cargo"));
        command.current_dir(project).args(&argv);
        if let Some(encoded) = &encoded_rustflags {
            // Cargo reads CARGO_ENCODED_RUSTFLAGS before RUSTFLAGS; drop the latter so the child
            // has one unambiguous source.
            command
                .env("CARGO_ENCODED_RUSTFLAGS", encoded)
                .env_remove("RUSTFLAGS");
        }
        let (messages, diagnostics) = process::output(
            &mut command,
            "Install Rust and the wasm32-unknown-unknown target on the build host",
        )?;
        if !diagnostics.is_empty() {
            out!("{diagnostics}");
        }
        wasm_artifact(&messages, name)
    }

    fn bindgen(&self, wasm: &Path, out_dir: &Path) -> Result<()> {
        process::run(
            regia_core::program::command_at(tool("REGIA_WASM_BINDGEN", "wasm-bindgen"))
                .arg(wasm)
                .args([
                    "--target",
                    "web",
                    "--no-typescript",
                    "--out-name",
                    "game",
                    "--out-dir",
                ])
                .arg(out_dir),
            "Provide matching wasm-bindgen",
        )
    }

    fn wasm_opt(&self, input: &Path, output: &Path, args: &[&str]) -> Result<()> {
        process::run(
            regia_core::program::command_at(tool("REGIA_WASM_OPT", "wasm-opt"))
                .args(args)
                .arg(input)
                .arg("-o")
                .arg(output),
            "Install Binaryen's wasm-opt (version_133) or set REGIA_WASM_OPT",
        )
    }

    fn browser_smoke(&self, stage: &Path, scratch: &Path) -> Result<String> {
        startup::check(stage, scratch)
    }

    fn brotli(&self, input: &Path, output: &Path) -> Result<()> {
        process::run(
            regia_core::program::command_at(tool("REGIA_BROTLI", "brotli"))
                .args(["-q", "11", "-f", "-o"])
                .arg(output)
                .arg(input),
            "Install the brotli command-line encoder or set REGIA_BROTLI",
        )
    }
}

/// Host directories remapped out of the compiled wasm under ADR-10354.
struct RemapRoots<'a> {
    home: Option<&'a Path>,
    cargo_home: Option<&'a Path>,
    workspace: &'a Path,
    target_dir: &'a Path,
}

/// Rustflags cargo takes from the environment, in cargo's own precedence:
/// `CARGO_ENCODED_RUSTFLAGS` (flags separated by U+001F; set but empty means no flags), else
/// whitespace-split `RUSTFLAGS`. `None` when neither is set: only then does cargo apply
/// config-file and `--config` `target.<triple>.rustflags`.
pub(super) fn env_rustflags(
    encoded: Option<std::ffi::OsString>,
    plain: Option<std::ffi::OsString>,
) -> Result<Option<Vec<String>>> {
    let text = |name: &str, value: std::ffi::OsString| {
        value.into_string().map_err(|_| {
            anyhow::anyhow!("web_rustflags_invalid: {name} is not valid UTF-8 (cargo rejects it too)")
        })
    };
    if let Some(encoded) = encoded {
        let encoded = text("CARGO_ENCODED_RUSTFLAGS", encoded)?;
        if encoded.is_empty() {
            return Ok(Some(Vec::new()));
        }
        return Ok(Some(encoded.split('\u{1f}').map(str::to_owned).collect()));
    }
    match plain {
        Some(plain) => Ok(Some(
            text("RUSTFLAGS", plain)?
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        )),
        None => Ok(None),
    }
}

/// The `CARGO_ENCODED_RUSTFLAGS` value of a shipping build whose host set `RUSTFLAGS` or
/// `CARGO_ENCODED_RUSTFLAGS`: the inherited flags followed by the four ADR-10354 remaps (most
/// specific last), so every rustc invocation of the target graph (engine and crates.io rlibs as
/// well as the game cdylib) maps build-machine paths away (ADR-11832).
fn shipping_encoded_rustflags(mut inherited: Vec<String>, roots: &RemapRoots<'_>) -> String {
    inherited.extend(super::remap_prefix_flags(
        roots.home,
        roots.cargo_home,
        roots.workspace,
        roots.target_dir,
    ));
    inherited.join("\u{1f}")
}

/// `cargo rustc` arguments for the game cdylib.
///
/// Appends the four ADR-10354 `--remap-path-prefix` flags (home `/builder`, cargo home `/cargo`,
/// workspace `/regia`, target dir `/target`) after `-C link-arg=--max-memory=<bytes>` on the
/// `cargo rustc --` tail, which reaches only the final cdylib (ADR-11666). `config_remaps` adds
/// `--config target.wasm32-unknown-unknown.rustflags=[...]` so dependency crates receive the same
/// remaps; cargo honors it only when neither `RUSTFLAGS` nor `CARGO_ENCODED_RUSTFLAGS` is set, so
/// a shipping build with either set passes the remaps through `shipping_encoded_rustflags`
/// instead (ADR-11832).
fn cargo_build_args(
    package: &str,
    cargo_profile: &str,
    maximum_memory: u64,
    config_remaps: bool,
    roots: &RemapRoots<'_>,
) -> Vec<String> {
    let mut args = vec![
        "rustc".to_owned(),
        "--locked".to_owned(),
        "--lib".to_owned(),
        "--profile".to_owned(),
        cargo_profile.to_owned(),
        "--target".to_owned(),
        TARGET.to_owned(),
        "--package".to_owned(),
        package.to_owned(),
        "--message-format=json-render-diagnostics".to_owned(),
    ];
    if config_remaps {
        args.push("--config".to_owned());
        args.push(super::remap_config_paths(
            TARGET,
            roots.home,
            roots.cargo_home,
            roots.workspace,
            roots.target_dir,
        ));
    }
    args.push("--".to_owned());
    args.push("-C".to_owned());
    args.push(format!("link-arg=--max-memory={maximum_memory}"));
    args.extend(super::remap_prefix_flags(
        roots.home,
        roots.cargo_home,
        roots.workspace,
        roots.target_dir,
    ));
    args
}

/// The wasm-bindgen version pinned by the workspace lock.
fn locked_bindgen_version(workspace: &Path) -> Result<String> {
    let lock: toml::Value = toml::from_str(
        &std::fs::read_to_string(workspace.join("Cargo.lock"))
            .context("web_bindgen_version: reading Cargo.lock")?,
    )?;
    lock.get("package")
        .and_then(toml::Value::as_array)
        .and_then(|packages| {
            packages
                .iter()
                .find(|p| p.get("name").and_then(toml::Value::as_str) == Some("wasm-bindgen"))
        })
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .context("web_bindgen_version: locked wasm-bindgen package missing")
}

/// Checks the optimizer before anything is built: shipping needs the pinned `wasm-opt`;
/// development needs it too unless `--skip-wasm-opt` records the skip.
fn optimizer_plan(tools: &dyn WebTools, mode: Mode, skip: bool) -> Result<Optimizer> {
    if skip {
        return Ok(Optimizer::SkippedDevelopment);
    }
    let Some(version) = tools.wasm_opt_version() else {
        bail!(
            "web_optimizer_missing: {} needs Binaryen's wasm-opt version_{} (PATH or REGIA_WASM_OPT){}",
            if mode == Mode::Shipping {
                "a shipping browser package"
            } else {
                "this browser package"
            },
            web::PINNED_WASM_OPT_VERSION,
            if mode == Mode::Development {
                "; pass --skip-wasm-opt to package unoptimized for development"
            } else {
                ""
            }
        );
    };
    let pinned = format!("(version_{})", web::PINNED_WASM_OPT_VERSION);
    if !version.contains(&pinned) {
        bail!(
            "web_optimizer_version: need wasm-opt version_{}, found {version:?}",
            web::PINNED_WASM_OPT_VERSION
        );
    }
    Ok(Optimizer::Applied {
        version,
        args: WASM_OPT_ARGS.iter().map(|a| (*a).to_owned()).collect(),
    })
}

/// Role of a staged package path. `eager` names a page pack's files that load before its scene is
/// shown.
fn role_of(path: &str, eager: &BTreeSet<String>) -> FileRole {
    let single = VariantName::Single.dir();
    for encoding in [("br", ".br"), ("gzip", ".gz")] {
        if let Some(of) = path.strip_suffix(encoding.1)
            && (of.ends_with(".wasm") || of.ends_with(".js"))
        {
            return FileRole::Encoded {
                of: of.to_owned(),
                encoding: encoding.0.to_owned(),
            };
        }
    }
    if path == web::BOOTSTRAP_FILE {
        FileRole::Bootstrap
    } else if path == format!("{single}/game.js") {
        FileRole::Glue(VariantName::Single)
    } else if path == format!("{single}/game.wasm") {
        FileRole::Wasm(VariantName::Single)
    } else if path.starts_with("host/") {
        FileRole::Host
    } else if eager.contains(path) {
        FileRole::EagerPack
    } else if path.starts_with("packs/") {
        FileRole::LazyPack
    } else {
        FileRole::Notice
    }
}

/// Every file under `root`, package-relative with `/` separators, sorted.
fn list_files(root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .context("web_staging_failed: path outside staging")?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push(rel);
            } else {
                bail!(
                    "web_staging_failed: {} is neither a file nor a directory",
                    entry.path().display()
                );
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Measures one staged file: size, gzip, Brotli (when an encoder is available) and BLAKE3.
fn record(
    stage: &Path,
    scratch: &Path,
    path: &str,
    tools: &dyn WebTools,
    brotli: bool,
    eager: &BTreeSet<String>,
) -> Result<FileRecord> {
    let file = stage.join(path);
    let bytes = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let brotli_bytes = if brotli {
        let out = scratch.join("measure.br");
        tools.brotli(&file, &out)?;
        let len = std::fs::metadata(&out)?.len();
        std::fs::remove_file(&out)?;
        Some(len)
    } else {
        None
    };
    Ok(FileRecord {
        path: path.to_owned(),
        role: role_of(path, eager),
        bytes: bytes.len() as u64,
        gzip_bytes: web::gzip_len(&bytes)?,
        brotli_bytes,
        blake3: web::blake3_hex(&bytes),
    })
}

/// Writes `bytes` to `path` through a temporary file and a rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("regia-tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))?;
    Ok(())
}

/// Reads the cooked files `[web.page]` names, in config order.
fn read_page_sources(project: &Path, page: &web::PageConfig) -> Result<Vec<(web::PageSource, Vec<u8>)>> {
    page.sources()?
        .into_iter()
        .map(|source| {
            let bytes = std::fs::read(project.join(&source.path))
                .with_context(|| format!("web_page_pack_missing: {}: cook the project first", source.path))?;
            Ok((source, bytes))
        })
        .collect()
}

/// Replaces the staged whole cooked files with their chunk files and the scene index. Returns the
/// files that load before the scene is shown.
fn split_page_pack(
    stage: &Path,
    page: &web::PageConfig,
    sources: &[(web::PageSource, Vec<u8>)],
) -> Result<BTreeSet<String>> {
    // The hygiene pass may have rewritten a staged file, so the index describes the staged bytes.
    let mut staged = Vec::with_capacity(sources.len());
    for (source, _) in sources {
        let path = stage.join(WEB_SCENE_PACK_DIR).join(source.staged_name());
        let bytes = std::fs::read(&path)
            .with_context(|| format!("web_staging_failed: reading {}", path.display()))?;
        std::fs::remove_file(&path)?;
        staged.push((source.clone(), bytes));
    }
    let pack = page.pack(&staged)?;
    for (path, bytes) in &pack.chunks {
        std::fs::write(stage.join(path), bytes)
            .with_context(|| format!("web_staging_failed: writing {path}"))?;
    }
    std::fs::write(stage.join(WEB_SCENE_FILE), pack.scene.to_json()?)?;
    Ok(pack.eager_files())
}

/// Whether `output` holds a previous browser package (which a new package may replace).
fn is_previous_package(output: &Path) -> bool {
    std::fs::read_to_string(output.join(web::MANIFEST_FILE))
        .ok()
        .and_then(|text| web::manifest_version(text.as_bytes()).ok().flatten())
        .is_some()
}

fn cdylib_target(manifest: &toml::Value) -> Result<(&str, String)> {
    let package = manifest
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .context("web_cdylib_missing: package.name")?;
    let lib = manifest
        .get("lib")
        .context("web_cdylib_missing: add [lib] crate-type = [\"cdylib\", \"rlib\"]")?;
    if !lib
        .get("crate-type")
        .and_then(toml::Value::as_array)
        .is_some_and(|kinds| kinds.iter().any(|v| v.as_str() == Some("cdylib")))
    {
        bail!("web_cdylib_missing: [lib] must include crate-type cdylib");
    }
    let name = lib
        .get("name")
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| package.replace('-', "_"));
    Ok((package, name))
}

fn check_dependencies(tree: &str) -> Result<()> {
    let mut chain = Vec::new();
    for line in tree.lines().filter(|line| !line.trim().is_empty()) {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let depth: usize = line[..digits]
            .parse()
            .context("web_cargo_output_invalid: tree depth")?;
        if depth > chain.len() {
            bail!("web_cargo_output_invalid: invalid dependency depth");
        }
        chain.truncate(depth);
        let (package, features) = line[digits..]
            .split_once('|')
            .context("web_cargo_output_invalid: dependency features")?;
        let name = package
            .split_whitespace()
            .next()
            .context("web_cargo_output_invalid: dependency name")?;
        chain.push(name);
        let native = matches!(
            name,
            "regia_agent" | "regia_net" | "regia_steam" | "regia_xr" | "regia_script_lua"
        );
        let feature = if matches!(name, "regia" | "regia_render") {
            features
                .split(',')
                .find(|feature| matches!(*feature, "dev-assets" | "static-dxc" | "dlss" | "xess"))
        } else {
            None
        };
        if native || feature.is_some() {
            bail!(
                "web_dependency_unsupported: {}{}; this bring-up package has no browser adapter for that native facility",
                chain.join(" -> "),
                feature
                    .map(|feature| format!(" feature {feature}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

fn wasm_artifact(messages: &str, name: &str) -> Result<PathBuf> {
    let mut found = None;
    for line in messages.lines() {
        let record: serde_json::Value = serde_json::from_str(line).context("web_cargo_output_invalid")?;
        if record["reason"] != "compiler-artifact"
            || record["target"]["name"] != name
            || !record["target"]["crate_types"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|v| v == "cdylib"))
        {
            continue;
        }
        for path in record["filenames"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            let path = PathBuf::from(path);
            if path.extension().is_some_and(|ext| ext == "wasm") && found.replace(path).is_some() {
                bail!("web_cargo_output_invalid: multiple wasm cdylibs");
            }
        }
    }
    found.context("web_cdylib_missing: cargo produced no matching wasm cdylib")
}

struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not remove browser package staging directory");
        }
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A fresh directory beside `output` (same filesystem, so publishing is a rename).
fn sibling_dir(output: &Path, tag: &str) -> Result<Staging> {
    let parent = output
        .parent()
        .context("web_output_invalid: no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let path = parent.join(format!(
        ".regia-web-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&path).context("web_staging_failed")?;
    Ok(Staging(path))
}

/// Builds a browser package with the real tools.
pub(super) fn package(project: &Path, args: &PackageArgs) -> Result<PathBuf> {
    package_with(project, args, &RealTools)
}

/// Builds a browser package: every check runs on the staged copy, and the output is replaced
/// only after all of them passed.
pub(super) fn package_with(project: &Path, args: &PackageArgs, tools: &dyn WebTools) -> Result<PathBuf> {
    let _span = tracing::info_span!("package_web").entered();
    let mode = validate(args)?;
    let shipping = mode == Mode::Shipping;
    let output = args.out.clone().unwrap_or_else(|| project.join("dist/web"));
    let output = std::path::absolute(output)?;
    let replaces = std::fs::symlink_metadata(&output).is_ok();
    if replaces && !is_previous_package(&output) {
        bail!(
            "web_output_exists: {} exists and is not a browser package; choose a new --out directory (existing output is preserved)",
            output.display()
        );
    }
    let regia_toml = std::fs::read_to_string(project.join("Regia.toml")).context("reading Regia.toml")?;
    let config = web::web_config_from_regia_toml(&regia_toml)?;
    if config.page.is_none()
        && (project.join("assets").try_exists()? || project.join("content").try_exists()?)
    {
        bail!(
            "web_assets_unsupported: browser runtime fetch/cook integration is not implemented (assets phase, W04); use an asset-free game, or name cooked files in Regia.toml [web.page]"
        );
    }
    let page_sources = match &config.page {
        Some(page) => {
            let sources = read_page_sources(project, page)?;
            // Refuse files that cannot be indexed before the long wasm build.
            page.pack(&sources)?;
            sources
        }
        None => Vec::new(),
    };
    let title = super::Manifest::load(project)
        .map(|m| m.project.name)
        .unwrap_or_else(|_| "Regia Game".to_owned());
    let manifest: toml::Value = toml::from_str(&std::fs::read_to_string(project.join("Cargo.toml"))?)?;
    let (package, name) = cdylib_target(&manifest)?;
    let workspace = tools.workspace_root(project)?;
    let expected = tools.locked_bindgen_version(&workspace)?;
    let bindgen_version = tools.bindgen_version()?;
    if bindgen_version != format!("wasm-bindgen {expected}") {
        bail!("web_bindgen_version: need wasm-bindgen {expected}; got {bindgen_version}");
    }
    let optimizer = optimizer_plan(tools, mode, args.skip_wasm_opt)?;
    let brotli_version = tools.brotli_version();
    if shipping && brotli_version.is_none() {
        bail!(
            "web_brotli_missing: shipping browser packages measure and ship Brotli q11 encodings; install brotli or set REGIA_BROTLI"
        );
    }
    check_dependencies(&tools.cargo_tree(project, package)?)?;
    let cargo_profile = if shipping { "web-release" } else { "dev" };
    if args.dry_run {
        outln!(
            "web {}: {package} cdylib -> {} ({TARGET}, cargo profile {cargo_profile}); no build or package written",
            if shipping { "shipping" } else { "dev" },
            output.display()
        );
        return Ok(output);
    }
    // A wasm module without an explicit maximum may grow to the wasm32 ceiling, which
    // exceeds the default shipping budget. Set the ceiling on this final cdylib only.
    let linker_maximum_memory = config.budgets.maximum_memory_mib.unwrap_or(512).min(4096) * web::MIB;
    let wasm = tools.cargo_build(
        project,
        &workspace,
        package,
        &name,
        cargo_profile,
        linker_maximum_memory,
    )?;
    let stage = sibling_dir(&output, "stage")?;
    let scratch = sibling_dir(&output, "scratch")?;
    let single = stage.0.join(VariantName::Single.dir());
    std::fs::create_dir_all(&single)?;
    tools.bindgen(&wasm, &scratch.0)?;
    let glue = std::fs::read_to_string(scratch.0.join("game.js"))
        .context("web_entry_missing: wasm-bindgen wrote no game.js")?;
    std::fs::write(single.join("game.js"), &glue)?;
    let bound = scratch.0.join("game_bg.wasm");
    match &optimizer {
        Optimizer::Applied { .. } => tools.wasm_opt(&bound, &single.join("game.wasm"), WASM_OPT_ARGS)?,
        Optimizer::SkippedDevelopment => {
            std::fs::copy(&bound, single.join("game.wasm"))
                .context("web_staging_failed: copying the wasm")?;
        }
    }
    let wasm_bytes = std::fs::read(single.join("game.wasm"))?;
    let summary = web::inspect_wasm(&wasm_bytes)?;
    web::check_wasm_resources(&summary, &glue, shipping)?;
    std::fs::write(stage.0.join(web::BOOTSTRAP_FILE), web::bootstrap_html(&title))?;
    let (rules, diagnostics) = if config.page.is_some() {
        (web::page_header_rules(), web::isolated_diagnostics_html())
    } else {
        (web::header_rules(), web::diagnostics_html())
    };
    std::fs::create_dir_all(stage.0.join("host"))?;
    std::fs::write(stage.0.join("host/_headers"), web::render_headers_file(&rules))?;
    std::fs::write(stage.0.join("host/nginx.conf"), web::render_nginx(&rules))?;
    std::fs::write(stage.0.join("host/diagnostics.html"), diagnostics)?;
    tools.write_notices(&stage.0, project, args.no_engine_credit)?;
    if shipping {
        for file in ["game.wasm", "game.js"] {
            let path = single.join(file);
            tools.brotli(&path, &single.join(format!("{file}.br")))?;
            std::fs::write(
                single.join(format!("{file}.gz")),
                web::gzip(&std::fs::read(&path)?)?,
            )?;
        }
    }
    // The hygiene scan reads whole paks, so they are staged whole and split afterwards.
    if config.page.is_some() {
        std::fs::create_dir_all(stage.0.join(WEB_SCENE_PACK_DIR))?;
    }
    for (source, bytes) in &page_sources {
        std::fs::write(stage.0.join(WEB_SCENE_PACK_DIR).join(source.staged_name()), bytes)
            .with_context(|| format!("web_staging_failed: staging {}", source.path))?;
    }
    super::check_package_hygiene(project, &stage.0, args.profile, None)?;
    let eager = match &config.page {
        Some(page) => split_page_pack(&stage.0, page, &page_sources)?,
        None => BTreeSet::new(),
    };
    // The written recipe must say what the rules say before it is checked against the files.
    if web::parse_headers_file(&std::fs::read_to_string(stage.0.join("host/_headers"))?)? != rules {
        bail!("web_headers_invalid: host/_headers does not round-trip");
    }
    let measure = |paths: &[String]| -> Result<Vec<FileRecord>> {
        paths
            .iter()
            .map(|p| record(&stage.0, &scratch.0, p, tools, brotli_version.is_some(), &eager))
            .collect()
    };
    let initial_memory = summary.memory_initial_pages.unwrap_or(0) * web::WASM_PAGE;
    let maximum_memory = summary.memory_maximum_pages.map(|p| p * web::WASM_PAGE);
    let variants = vec![
        Variant {
            name: VariantName::Single,
            state: VariantState::Present {
                wasm: "single/game.wasm".to_owned(),
                glue: "single/game.js".to_owned(),
                initial_memory,
                maximum_memory,
            },
        },
        web::threaded_absent(),
    ];
    let limits = web::budget_limits(&config.budgets);
    let before_report = measure(&list_files(&stage.0)?)?;
    let measures = web::measure_budgets(&before_report, &variants, &limits);
    let budgets = web::BudgetRecord { limits, measures };
    let report = web::size_report(&before_report, &budgets);
    out!("{report}");
    web::check_header_rules(&rules, &before_report)?;
    if config.page.is_some() {
        web::check_isolation(&rules, &before_report)?;
    }
    web::check_budgets(&budgets.measures)?;
    let mut endpoints = config.endpoints.clone();
    endpoints.sort();
    let toolchain = Toolchain {
        rustc: tools.rustc_version(),
        cargo_profile: cargo_profile.to_owned(),
        // Record only the packager's host-independent flags; raw `RUSTFLAGS` may carry
        // build-machine paths (ADR-10354, ADR-11666).
        rustflags: format!("-C link-arg=--max-memory={linker_maximum_memory}"),
        wasm_bindgen: bindgen_version,
        optimizer,
        brotli: brotli_version.clone(),
    };
    let write_manifest = |files: Vec<FileRecord>| -> Result<WebPackageManifest> {
        let packs = files
            .iter()
            .filter(|f| web::is_chunk_file(&f.path))
            .map(|f| web::PackRef {
                path: f.path.clone(),
                blake3: f.blake3.clone(),
                bytes: f.bytes,
            })
            .collect();
        let manifest = WebPackageManifest {
            schema: web::WEB_PACKAGE_SCHEMA.to_owned(),
            format_version: web::WEB_PACKAGE_FORMAT_VERSION,
            build_id: web::build_id(&files),
            profile: args.profile_name.clone(),
            development: !shipping,
            game: web::GameEntry {
                package: package.to_owned(),
                cdylib: name.clone(),
                export: web::GAME_ENTRY_EXPORT.to_owned(),
            },
            toolchain: toolchain.clone(),
            capabilities: vec!["webassembly".to_owned(), "webgpu|webgl2".to_owned()],
            variants: variants.clone(),
            files,
            packs,
            budgets: budgets.clone(),
            endpoints: endpoints.clone(),
        };
        write_atomic(
            &stage.0.join(web::MANIFEST_FILE),
            web::manifest_json(&manifest)?.as_bytes(),
        )?;
        Ok(manifest)
    };
    if shipping {
        // A game may read its own manifest as it starts, so the check runs on a complete package. The
        // manifest goes away again because the published one also lists the check's report.
        write_manifest(before_report)?;
        let smoke = tools.browser_smoke(&stage.0, &scratch.0)?;
        std::fs::remove_file(stage.0.join(web::MANIFEST_FILE))?;
        write_atomic(&stage.0.join("host/browser-smoke.txt"), smoke.as_bytes())?;
    }
    write_atomic(&stage.0.join("host/size-report.txt"), report.as_bytes())?;
    let manifest = write_manifest(measure(&list_files(&stage.0)?)?)?;
    // Re-read the staged package exactly as a verifier would before it is published.
    let stage_root = stage.0.clone();
    web::verify_package(&manifest, &list_files(&stage.0)?, &|p| {
        std::fs::read(stage_root.join(p))
    })?;
    publish(&stage, &output, replaces)?;
    super::final_artifact_hook(project, &output, args.profile, &[], None)?;
    outln!(
        "web {} package: {} (serve over localhost or HTTPS; host/_headers and host/nginx.conf give the headers)",
        if shipping { "shipping" } else { "dev" },
        output.display()
    );
    Ok(output)
}

/// Swaps the staged package in. A previous package is moved aside first and restored if the
/// final rename fails, so a failure never leaves the output missing or half written.
fn publish(stage: &Staging, output: &Path, replaces: bool) -> Result<()> {
    if !replaces {
        if std::fs::symlink_metadata(output).is_ok() {
            bail!("web_output_exists: output appeared during the build");
        }
        return std::fs::rename(&stage.0, output).context("web_publish_failed");
    }
    if !is_previous_package(output) {
        bail!("web_output_exists: output changed during the build and is no longer a browser package");
    }
    let old = sibling_dir(output, "previous")?;
    std::fs::remove_dir(&old.0)?;
    std::fs::rename(output, &old.0).context("web_publish_failed: moving the previous package aside")?;
    if let Err(error) = std::fs::rename(&stage.0, output) {
        std::fs::rename(&old.0, output).context("web_publish_failed: restoring the previous package")?;
        return Err(error).context("web_publish_failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Platform;
    use std::process::Command;

    use super::*;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        args: PackageArgs,
    }

    #[test]
    fn browser_target_alias_is_exclusive_and_refusals_precede_tools() -> Result<()> {
        use clap::Parser;
        for flag in ["--target", "--platform"] {
            let parsed = TestCli::try_parse_from(["test", flag, "web"])?;
            assert_eq!(parsed.args.platform, Platform::Web);
            validate(&parsed.args)?;
        }
        assert!(TestCli::try_parse_from(["test", "--target", "web", "--platform", "linux"]).is_err());
        assert!(TestCli::try_parse_from(["test", "--target", "wasm32-unknown-unknown"]).is_err());
        for option in ["--server", "--steam", "--sign"] {
            let parsed = TestCli::try_parse_from(["test", "--target", "web", option])?;
            assert!(validate(&parsed.args).is_err());
        }
        // `shipping` is accepted once `run` resolved it to the cargo shipping profile (ADR-11454);
        // named `[profiles]` entries stay refused.
        let mut shipping = TestCli::try_parse_from(["test", "--target", "web", "--profile", "shipping"])?;
        assert!(validate(&shipping.args).is_err(), "unresolved shipping profile");
        shipping.args.profile = Profile::Shipping;
        assert_eq!(validate(&shipping.args)?, Mode::Shipping);
        let named = TestCli::try_parse_from(["test", "--target", "web", "--profile", "demo"])?;
        assert!(validate(&named.args).is_err());
        Ok(())
    }

    #[test]
    fn cargo_manifest_refusals_are_errors_and_library_names_are_resolved() -> Result<()> {
        for source in [
            "[workspace]",
            "[package]\nname = 'game'",
            "[package]\nname = 'game'\n[lib]\ncrate-type = ['rlib']",
        ] {
            let manifest = toml::from_str(source)?;
            assert!(cdylib_target(&manifest).is_err());
        }
        let manifest = toml::from_str("[package]\nname = 'my-game'\n[lib]\ncrate-type = ['cdylib', 'rlib']")?;
        assert_eq!(cdylib_target(&manifest)?, ("my-game", "my_game".to_owned()));
        Ok(())
    }

    #[test]
    fn required_default_plugins_are_not_silently_disabled() -> Result<()> {
        let root = regia_test_utils::TempDir::new("web-default-plugin");
        std::fs::create_dir_all(root.path().join("src"))?;
        std::fs::create_dir_all(root.path().join("native/src"))?;
        std::fs::write(root.path().join("src/lib.rs"), "")?;
        std::fs::write(root.path().join("native/src/lib.rs"), "")?;
        std::fs::write(
            root.path().join("Cargo.toml"),
            r#"[package]
name = "game"
version = "0.0.0"
edition = "2024"
[workspace]
members = ["native"]
resolver = "3"
[features]
default = ["dep:regia_net"]
[dependencies]
regia_net = { path = "native", optional = true }
"#,
        )?;
        std::fs::write(
            root.path().join("native/Cargo.toml"),
            "[package]\nname = \"regia_net\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )?;
        let lock = Command::new(tool("CARGO", "cargo"))
            .current_dir(root.path())
            .args(["generate-lockfile", "--offline"])
            .output()?;
        assert!(lock.status.success(), "{}", String::from_utf8_lossy(&lock.stderr));
        let tree = RealTools.cargo_tree(root.path(), "game")?;
        let error = check_dependencies(&tree).expect_err("required default native plugin must be diagnosed");
        assert!(error.to_string().contains("game -> regia_net"), "{error}");
        Ok(())
    }

    #[test]
    fn native_dependencies_report_the_selected_root_chain() -> Result<()> {
        check_dependencies("0game v1|\n1regia v1|client\n2regia_core v1|\n")?;
        let error = check_dependencies("0game v1|\n1regia v1|client,net\n2regia_net v1|\n")
            .expect_err("native UDP refused");
        assert!(error.to_string().contains("game -> regia -> regia_net"));
        assert!(check_dependencies("0game v1|\n1regia v1|client,dlss\n").is_err());
        assert!(check_dependencies("broken").is_err());
        Ok(())
    }

    #[test]
    fn artifact_selection_uses_cargo_records_not_target_directory_guesses() -> Result<()> {
        let messages = concat!(
            "{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"dependency\",\"crate_types\":[\"rlib\"]},\"filenames\":[\"/target/dep.wasm\"]}\n",
            "{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"my_game\",\"crate_types\":[\"cdylib\",\"rlib\"]},\"filenames\":[\"/custom/my_game.wasm\",\"/custom/my_game.rlib\"]}\n"
        );
        assert_eq!(
            wasm_artifact(messages, "my_game")?,
            PathBuf::from("/custom/my_game.wasm")
        );
        assert!(wasm_artifact(messages, "missing").is_err());
        assert!(wasm_artifact("not json", "my_game").is_err());
        Ok(())
    }

    #[test]
    fn output_refusal_preserves_existing_files_and_does_not_start_tools() -> Result<()> {
        let project = regia_test_utils::TempDir::new("web-package-refusal");
        let output = project.path().join("dist");
        std::fs::create_dir(&output)?;
        std::fs::write(output.join("keep"), b"owner data")?;
        let mut args = super::super::tests::package_args(project.path());
        args.platform = Platform::Web;
        args.out = Some(output.clone());
        let error = package(project.path(), &args).expect_err("existing output is refused");
        assert!(error.to_string().contains("web_output_exists"));
        assert_eq!(std::fs::read(output.join("keep"))?, b"owner data");
        Ok(())
    }

    // ---- Acceptance (ADR-11454): the full staging/publish path with fake tools. ----

    use std::cell::Cell;
    use std::collections::BTreeMap;

    fn leb(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        leb(body.len() as u64, out);
        out.extend_from_slice(body);
    }

    /// A synthetic module: memory (initial/max pages), exports, custom sections and `pad` bytes of
    /// incompressible data, so budgets can be driven past their limits deterministically.
    fn wasm(initial: u64, maximum: u64, exports: &[&str], customs: &[&str], pad: usize) -> Vec<u8> {
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        let mut customs: Vec<&str> = customs.to_vec();
        if pad > 0 {
            customs.push("pad");
        }
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for custom in customs {
            let mut body = Vec::new();
            leb(custom.len() as u64, &mut body);
            body.extend_from_slice(custom.as_bytes());
            if custom == "pad" {
                for _ in 0..pad {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    body.push((seed >> 24) as u8);
                }
            }
            section(0, &body, &mut out);
        }
        let mut memory = vec![1, 0x01];
        leb(initial, &mut memory);
        leb(maximum, &mut memory);
        section(5, &memory, &mut out);
        let mut export = Vec::new();
        leb(exports.len() as u64, &mut export);
        for e in exports {
            leb(e.len() as u64, &mut export);
            export.extend_from_slice(e.as_bytes());
            export.push(0);
            leb(0, &mut export);
        }
        section(7, &export, &mut out);
        out
    }

    const GLUE: &str =
        "export function start_web(canvas, backend, frames) {}\nexport default async function init() {}\n";

    /// Fake tools: cargo writes `bound` as the cdylib, wasm-bindgen writes `glue` + the module,
    /// wasm-opt writes `optimized` (or copies), brotli copies (transfer = raw: worst case).
    struct Fake {
        dir: PathBuf,
        bound: Vec<u8>,
        optimized: Option<Vec<u8>>,
        glue: String,
        wasm_opt: Option<String>,
        brotli: bool,
        tree: String,
        builds: Cell<u32>,
        bindgens: Cell<u32>,
        maximum_memory: Cell<u64>,
        smoke_ok: bool,
        smokes: Cell<u32>,
    }

    impl Fake {
        fn new(dir: &Path) -> Self {
            let clean = wasm(17, 8_192, &["memory", "start_web"], &["producers"], 0);
            Self {
                dir: dir.to_path_buf(),
                bound: wasm(17, 8_192, &["memory", "start_web"], &["name", "producers"], 0),
                optimized: Some(clean),
                glue: GLUE.to_owned(),
                wasm_opt: Some(format!(
                    "wasm-opt version {0} (version_{0})",
                    web::PINNED_WASM_OPT_VERSION
                )),
                brotli: true,
                tree: "0game v0.1.0|\n1regia v0.1.0|client\n2regia_core v0.1.0|\n".to_owned(),
                builds: Cell::new(0),
                bindgens: Cell::new(0),
                maximum_memory: Cell::new(0),
                smoke_ok: true,
                smokes: Cell::new(0),
            }
        }
    }

    impl WebTools for Fake {
        fn workspace_root(&self, project: &Path) -> Result<PathBuf> {
            Ok(project.to_path_buf())
        }
        fn locked_bindgen_version(&self, _: &Path) -> Result<String> {
            Ok("0.2.129".to_owned())
        }
        fn write_notices(&self, stage: &Path, _: &Path, _: bool) -> Result<()> {
            std::fs::write(stage.join("THIRD_PARTY_NOTICES.md"), "notices\n")?;
            Ok(())
        }
        fn rustc_version(&self) -> String {
            "rustc 1.99.0 (fake)".to_owned()
        }
        fn bindgen_version(&self) -> Result<String> {
            Ok("wasm-bindgen 0.2.129".to_owned())
        }
        fn wasm_opt_version(&self) -> Option<String> {
            self.wasm_opt.clone()
        }
        fn brotli_version(&self) -> Option<String> {
            self.brotli.then(|| "brotli 1.2.1 (fake)".to_owned())
        }
        fn cargo_tree(&self, _: &Path, _: &str) -> Result<String> {
            Ok(self.tree.clone())
        }
        fn cargo_build(
            &self,
            _: &Path,
            _: &Path,
            _: &str,
            name: &str,
            _: &str,
            maximum_memory: u64,
        ) -> Result<PathBuf> {
            self.maximum_memory.set(maximum_memory);
            self.builds.set(self.builds.get() + 1);
            let path = self.dir.join(format!("{name}.wasm"));
            std::fs::write(&path, &self.bound)?;
            Ok(path)
        }
        fn bindgen(&self, wasm: &Path, out_dir: &Path) -> Result<()> {
            self.bindgens.set(self.bindgens.get() + 1);
            std::fs::copy(wasm, out_dir.join("game_bg.wasm"))?;
            std::fs::write(out_dir.join("game.js"), &self.glue)?;
            Ok(())
        }
        fn wasm_opt(&self, input: &Path, output: &Path, args: &[&str]) -> Result<()> {
            assert_eq!(args, WASM_OPT_ARGS);
            match &self.optimized {
                Some(bytes) => std::fs::write(output, bytes)?,
                None => {
                    std::fs::copy(input, output)?;
                }
            }
            Ok(())
        }
        fn browser_smoke(&self, stage: &Path, _: &Path) -> Result<String> {
            self.smokes.set(self.smokes.get() + 1);
            // The game starts here, so the stage must read like the published folder.
            let manifest =
                std::fs::read(stage.join(web::MANIFEST_FILE)).context("no manifest in the stage")?;
            if let Ok(scene) = std::fs::read(stage.join(regia_asset::web::WEB_SCENE_FILE)) {
                regia_asset::web::WebPageScene::parse_published(&manifest, &scene)?;
            }
            if !self.smoke_ok {
                bail!("web_browser_failed: injected startup failure");
            }
            Ok("browser: fake\nentry startup: passed\n".to_owned())
        }
        fn brotli(&self, input: &Path, output: &Path) -> Result<()> {
            std::fs::copy(input, output)?;
            Ok(())
        }
    }

    /// A temp project: an asset-free cdylib game with a `Regia.toml` (`extra` appended).
    fn project(tag: &str, extra: &str) -> Result<regia_test_utils::TempDir> {
        let dir = regia_test_utils::TempDir::new(tag);
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"game\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n",
        )?;
        std::fs::write(
            dir.path().join("Regia.toml"),
            format!(
                "[project]\nname = \"Web Fixture\"\nid = \"com.test.web\"\nversion = \"0.1.0\"\nbuild_number = 1\nengine = \"0.1\"\n{extra}"
            ),
        )?;
        Ok(dir)
    }

    fn args_for(project: &Path, out: &Path, shipping: bool) -> PackageArgs {
        let mut args = super::super::tests::package_args(project);
        args.platform = Platform::Web;
        args.out = Some(out.to_path_buf());
        if shipping {
            args.profile_name = "shipping".to_owned();
            args.profile = Profile::Shipping;
        }
        args
    }

    /// Every file of a directory tree with its bytes.
    fn snapshot(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut out = BTreeMap::new();
        for path in list_files(dir)? {
            out.insert(path.clone(), std::fs::read(dir.join(&path))?);
        }
        Ok(out)
    }

    fn leftovers(parent: &Path) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(parent)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(".regia-web-") {
                found.push(name);
            }
        }
        Ok(found)
    }

    fn manifest_of(out: &Path) -> Result<WebPackageManifest> {
        Ok(web::parse_manifest(&std::fs::read_to_string(
            out.join(web::MANIFEST_FILE),
        )?)?)
    }

    #[test]
    fn web_package_selectors_refuse_atomically() -> Result<()> {
        use clap::Parser;
        let dir = project("web-sel", "")?;
        let fake = Fake::new(dir.path());
        // Both selectors parse to the same platform and build byte-identical packages.
        let mut built = Vec::new();
        for flag in ["--target", "--platform"] {
            let out = dir.path().join(format!("out{flag}"));
            let parsed =
                TestCli::try_parse_from(["regia", flag, "web", "--profile", "shipping", "--skip-wasm-opt"])?;
            assert_eq!(parsed.args.platform, Platform::Web);
            let mut args = args_for(dir.path(), &out, true);
            args.skip_wasm_opt = parsed.args.skip_wasm_opt;
            assert!(
                validate(&args).is_err(),
                "--skip-wasm-opt is refused for shipping"
            );
            args.skip_wasm_opt = false;
            package_with(dir.path(), &args, &fake)?;
            built.push(snapshot(&out)?);
        }
        assert_eq!(
            built[0], built[1],
            "--target web and --platform web build the same package"
        );
        let out = dir.path().join("out--target");
        let prior = snapshot(&out)?;
        assert!(prior.contains_key(web::MANIFEST_FILE));
        // Contradictory or triple-shaped selectors never reach packaging.
        for argv in [
            &["regia", "--target", "web", "--platform", "linux"][..],
            &["regia", "--platform", "linux", "--target", "web"],
            &["regia", "--target", "web", "--target", "web"],
            &["regia", "--target", "wasm32-unknown-unknown"],
        ] {
            assert!(TestCli::try_parse_from(argv).is_err(), "{argv:?}");
        }
        // `--server` is refused by `regia package` itself before the project is read.
        let mut server = args_for(dir.path(), &out, true);
        server.server = true;
        let error = super::super::run(&server).expect_err("--server --target web");
        assert!(
            error.to_string().contains("server_platform_unsupported"),
            "{error}"
        );
        // A native-only plugin in the wasm graph is refused with its chain, before any build.
        let mut native = Fake::new(dir.path());
        native.tree = "0game v0.1.0|\n1regia v0.1.0|client,net\n2regia_net v0.1.0|\n".to_owned();
        let error =
            package_with(dir.path(), &args_for(dir.path(), &out, true), &native).expect_err("regia_net");
        assert!(
            error
                .to_string()
                .contains("web_dependency_unsupported: game -> regia -> regia_net"),
            "{error}"
        );
        assert_eq!((native.builds.get(), native.bindgens.get()), (0, 0));
        // A refusal after the build (bridge in the optimized module) also leaves no trace.
        let mut late = Fake::new(dir.path());
        late.optimized = Some(wasm(17, 8_192, &["memory", "start_web", "regiaAgent"], &[], 0));
        let error = package_with(dir.path(), &args_for(dir.path(), &out, true), &late).expect_err("bridge");
        assert!(error.to_string().contains("web_resource_invalid"), "{error}");
        assert_eq!(late.builds.get(), 1);
        assert_eq!(
            snapshot(&out)?,
            prior,
            "every refusal leaves the prior package byte-identical"
        );
        assert!(leftovers(dir.path())?.is_empty(), "{:?}", leftovers(dir.path())?);
        let mut startup_failure = Fake::new(dir.path());
        startup_failure.smoke_ok = false;
        let error = package_with(dir.path(), &args_for(dir.path(), &out, true), &startup_failure)
            .expect_err("browser startup must pass before publication");
        assert!(error.to_string().contains("web_browser_failed"), "{error}");
        assert_eq!(startup_failure.smokes.get(), 1);
        assert_eq!(snapshot(&out)?, prior);
        assert!(leftovers(dir.path())?.is_empty());
        // A directory that is not a browser package is never replaced.
        let foreign = dir.path().join("foreign");
        std::fs::create_dir(&foreign)?;
        std::fs::write(foreign.join("keep"), b"owner data")?;
        let error =
            package_with(dir.path(), &args_for(dir.path(), &foreign, true), &fake).expect_err("foreign");
        assert!(error.to_string().contains("web_output_exists"), "{error}");
        assert_eq!(std::fs::read(foreign.join("keep"))?, b"owner data");
        // A new successful build replaces the previous package as a whole.
        let mut changed = Fake::new(dir.path());
        changed.glue = format!("{GLUE}// rebuilt\n");
        package_with(dir.path(), &args_for(dir.path(), &out, true), &changed)?;
        let replaced = snapshot(&out)?;
        assert_ne!(replaced, prior);
        assert!(String::from_utf8_lossy(&replaced["single/game.js"]).contains("rebuilt"));
        assert!(leftovers(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn web_package_links_the_configured_memory_ceiling() -> Result<()> {
        for (extra, expected) in [
            ("", 512 * web::MIB),
            ("[web.budgets]\nmaximum_memory_mib = 768\n", 768 * web::MIB),
        ] {
            let dir = project("web-linker-memory", extra)?;
            let out = dir.path().join("dist");
            let mut fake = Fake::new(dir.path());
            fake.optimized = Some(wasm(
                17,
                expected / web::WASM_PAGE,
                &["memory", "start_web"],
                &[],
                0,
            ));
            package_with(dir.path(), &args_for(dir.path(), &out, true), &fake)?;
            assert_eq!(fake.maximum_memory.get(), expected);
            let manifest = manifest_of(&out)?;
            assert!(
                manifest
                    .toolchain
                    .rustflags
                    .contains(&format!("link-arg=--max-memory={expected}"))
            );
            assert!(
                matches!(manifest.variants[0].state, VariantState::Present { maximum_memory: Some(limit), .. } if limit == expected)
            );
        }
        Ok(())
    }

    #[test]
    fn web_package_enforces_budgets() -> Result<()> {
        let dir = project("web-budget", "")?;
        let out = dir.path().join("dist");
        package_with(
            dir.path(),
            &args_for(dir.path(), &out, true),
            &Fake::new(dir.path()),
        )?;
        let prior = snapshot(&out)?;
        let manifest = manifest_of(&out)?;
        // Every eager transfer is counted: bootstrap + glue + wasm, each at its Brotli size.
        let first = manifest
            .budgets
            .measures
            .iter()
            .find(|m| m.item == web::BudgetItem::FirstPlayable)
            .context("first_playable measured")?;
        let eager: u64 = manifest
            .files
            .iter()
            .filter(|f| f.role.eager_for(VariantName::Single))
            .map(FileRecord::transfer_bytes)
            .sum();
        assert_eq!(first.measured, eager);
        assert_eq!(first.files, ["index.html", "single/game.js", "single/game.wasm"]);
        assert!(
            manifest
                .budgets
                .measures
                .iter()
                .all(|m| m.variant != Some(VariantName::Threaded)),
            "the absent threaded variant is not measured"
        );
        // A synthetic 17 MiB incompressible module fails staging; the prior package survives.
        let mut big = Fake::new(dir.path());
        big.optimized = Some(wasm(
            17,
            8_192,
            &["memory", "start_web"],
            &[],
            (17 * web::MIB) as usize,
        ));
        let error =
            package_with(dir.path(), &args_for(dir.path(), &out, true), &big).expect_err("over budget");
        let text = error.to_string();
        assert_eq!(big.smokes.get(), 0, "budget refusal precedes browser execution");
        assert!(
            text.contains("web_budget_exceeded") && text.contains("startup_wasm (single)"),
            "{text}"
        );
        assert_eq!(snapshot(&out)?, prior);
        assert!(leftovers(dir.path())?.is_empty());
        // Initial memory over 128 MiB (2,049 pages) fails too.
        let mut memory = Fake::new(dir.path());
        memory.optimized = Some(wasm(2_049, 8_192, &["memory", "start_web"], &[], 0));
        let error = package_with(dir.path(), &args_for(dir.path(), &out, true), &memory).expect_err("memory");
        assert!(error.to_string().contains("initial_memory (single)"), "{error}");
        // An explicit project override admits the big module and is visible in the manifest and
        // the size report.
        let overridden = project(
            "web-budget-override",
            "[web.budgets]\nstartup_wasm_mib = 24\nfirst_playable_mib = 40\n",
        )?;
        let out = overridden.path().join("dist");
        let mut big = Fake::new(overridden.path());
        big.optimized = Some(wasm(
            17,
            8_192,
            &["memory", "start_web"],
            &[],
            (17 * web::MIB) as usize,
        ));
        package_with(overridden.path(), &args_for(overridden.path(), &out, true), &big)?;
        let manifest = manifest_of(&out)?;
        let limit = manifest
            .budgets
            .limits
            .iter()
            .find(|l| l.item == web::BudgetItem::StartupWasm)
            .context("startup limit")?;
        assert_eq!(
            (limit.limit, limit.source.as_str()),
            (24 * web::MIB, "Regia.toml [web.budgets] startup_wasm_mib = 24")
        );
        let report = std::fs::read_to_string(out.join("host/size-report.txt"))?;
        assert!(
            report.contains("Regia.toml [web.budgets] startup_wasm_mib = 24"),
            "{report}"
        );
        assert!(
            report.contains("over target"),
            "17 MiB is over the 8 MiB target:\n{report}"
        );
        Ok(())
    }

    #[test]
    fn web_package_checks_resources() -> Result<()> {
        let dir = project("web-res", "")?;
        let out = dir.path().join("dist");
        let fake = Fake::new(dir.path());
        package_with(dir.path(), &args_for(dir.path(), &out, true), &fake)?;
        let manifest = manifest_of(&out)?;
        // MIME and content encoding of every shipped file, from the written recipe.
        let rules = web::parse_headers_file(&std::fs::read_to_string(out.join("host/_headers"))?)?;
        web::check_header_rules(&rules, &manifest.files)?;
        let wasm_headers = web::headers_for(&rules, "/single/game.wasm");
        assert_eq!(
            wasm_headers.get("content-type").map(String::as_str),
            Some("application/wasm")
        );
        let br = web::headers_for(&rules, "/single/game.wasm.br");
        assert_eq!(br.get("content-encoding").map(String::as_str), Some("br"));
        assert!(manifest.files.iter().any(|f| f.path == "single/game.wasm.gz"));
        assert!(std::fs::read_to_string(out.join("host/nginx.conf"))?.contains("application/wasm wasm"));
        // Artifact hashes: the published package verifies; one changed byte does not.
        let root = out.clone();
        let list = list_files(&out)?;
        web::verify_package(&manifest, &list, &|p| std::fs::read(root.join(p)))?;
        let error = web::verify_package(&manifest, &list, &|p| {
            let mut bytes = std::fs::read(root.join(p))?;
            if p == "single/game.wasm" {
                bytes[9] ^= 1;
            }
            Ok(bytes)
        })
        .expect_err("tampered wasm");
        assert_eq!(error.code, "web_package_integrity");
        // Toolchain and variants recorded; threaded is an explicit placeholder.
        assert!(matches!(manifest.toolchain.optimizer, Optimizer::Applied { .. }));
        assert_eq!(manifest.toolchain.cargo_profile, "web-release");
        assert!(!manifest.development);
        assert!(
            manifest
                .variants
                .iter()
                .any(|v| v.name == VariantName::Threaded && matches!(v.state, VariantState::Absent { .. }))
        );
        assert!(!out.join("threaded").exists());
        // Tiny bootstrap.
        let bootstrap = manifest
            .files
            .iter()
            .find(|f| f.role == FileRole::Bootstrap)
            .context("bootstrap")?;
        assert!(bootstrap.bytes <= 4 * web::KIB, "{}", bootstrap.bytes);
        // Missing or wrong optimizer: refused before anything is built.
        let missing_dir = dir.path().join("missing");
        for (opt, code) in [
            (None, "web_optimizer_missing"),
            (
                Some("wasm-opt version 116 (version_116)".to_owned()),
                "web_optimizer_version",
            ),
        ] {
            let mut tools = Fake::new(dir.path());
            tools.wasm_opt = opt;
            for shipping in [true, false] {
                let error = package_with(dir.path(), &args_for(dir.path(), &missing_dir, shipping), &tools)
                    .expect_err(code);
                assert!(error.to_string().contains(code), "{error}");
            }
            assert_eq!(tools.builds.get(), 0);
        }
        let mut no_brotli = Fake::new(dir.path());
        no_brotli.brotli = false;
        let error = package_with(dir.path(), &args_for(dir.path(), &missing_dir, true), &no_brotli)
            .expect_err("brotli");
        assert!(error.to_string().contains("web_brotli_missing"), "{error}");
        assert!(!missing_dir.exists());
        // Development may skip the optimizer explicitly, and the manifest says so.
        let mut skip = Fake::new(dir.path());
        skip.wasm_opt = None;
        skip.brotli = false;
        let dev_out = dir.path().join("dev");
        let mut args = args_for(dir.path(), &dev_out, false);
        args.skip_wasm_opt = true;
        package_with(dir.path(), &args, &skip)?;
        let dev = manifest_of(&dev_out)?;
        assert_eq!(dev.toolchain.optimizer, Optimizer::SkippedDevelopment);
        assert!(dev.development && dev.toolchain.brotli.is_none());
        assert!(!dev_out.join("single/game.wasm.br").exists());
        // No production symbols or bridge: names left by the optimizer, a bridge export or bridge
        // glue are refused in shipping packages.
        for (optimized, glue) in [
            (
                wasm(17, 8_192, &["memory", "start_web"], &["name"], 0),
                GLUE.to_owned(),
            ),
            (
                wasm(
                    17,
                    8_192,
                    &["memory", "start_web", "__regia_agent_attach"],
                    &[],
                    0,
                ),
                GLUE.to_owned(),
            ),
            (
                wasm(17, 8_192, &["memory", "start_web"], &[], 0),
                format!("{GLUE}globalThis.regiaAgent = 1;\n"),
            ),
            (
                wasm(17, 8_192, &["memory", "start_web"], &[".debug_info"], 0),
                GLUE.to_owned(),
            ),
        ] {
            let mut tools = Fake::new(dir.path());
            tools.optimized = Some(optimized);
            tools.glue = glue;
            let error = package_with(dir.path(), &args_for(dir.path(), &missing_dir, true), &tools)
                .expect_err("resource");
            assert!(error.to_string().contains("web_resource_invalid"), "{error}");
        }
        assert!(!missing_dir.exists());
        assert!(leftovers(dir.path())?.is_empty());
        Ok(())
    }

    const PAGE_SCENE: &str = "assets/levels/beach.level.ron";
    const PAGE_SAND: &str = "assets/textures/sand.ktx2";
    const PAGE_FAR: &str = "assets/meshes/far.glb";

    fn noise(len: usize, mut seed: u32) -> Vec<u8> {
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    }

    /// A project whose `[web.page]` ships one cooked pak and one opaque geometry pack.
    fn page_project(tag: &str, page: &str) -> Result<regia_test_utils::TempDir> {
        use regia_asset::{AssetId, AssetManifest, ManifestEntry};
        use regia_asset_pipeline::pak_writer::{PakWriteOptions, write_pak};
        use regia_core::id::TypePathHash;

        let dir = project(tag, page)?;
        let cooked = dir.path().join("cooked");
        let blobs = dir.path().join("blobs");
        std::fs::create_dir_all(&cooked)?;
        std::fs::create_dir_all(&blobs)?;
        // Source assets stay on the build machine: a page pack ships the cooked files it names.
        std::fs::create_dir_all(dir.path().join("assets/levels"))?;
        std::fs::write(dir.path().join(PAGE_SCENE), "source")?;
        let (mut entries, mut manifest) = (Vec::new(), AssetManifest::default());
        for (path, ty, bytes) in [
            (PAGE_SCENE, "regia_scene::Level", b"(entities: [])".to_vec()),
            (PAGE_SAND, "regia_asset::CookedTexture", noise(20_000, 1)),
            (PAGE_FAR, "regia_render::Mesh", noise(900_000, 2)),
        ] {
            let id = AssetId::sub_asset(AssetId::NIL, path);
            std::fs::write(blobs.join(regia_asset::cooked_file_name(id)), bytes)?;
            entries.push((id, TypePathHash::of(ty)));
            manifest.entries.push(ManifestEntry {
                path: path.to_owned(),
                id,
                type_path: ty.to_owned(),
            });
        }
        write_pak(
            &cooked.join("beach.fpak"),
            &blobs,
            &entries,
            &manifest,
            &PakWriteOptions {
                compress: true,
                chunk_name: "beach".to_owned(),
                dependencies: Vec::new(),
                min_ratio: 0.0,
            },
        )?;
        let mut rocks = b"VGPK".to_vec();
        rocks.extend(noise(300_000, 3));
        std::fs::write(cooked.join("rocks.vgpack"), rocks)?;
        Ok(dir)
    }

    const PAGE: &str = "[web.page]\nname = \"beach\"\nscene = \"assets/levels/beach.level.ron\"\npacks = [\"cooked/beach.fpak\"]\ngeometry = [\"cooked/rocks.vgpack\"]\nstartup = [\"assets/textures/\"]\n";

    /// The page pack: wasm, loader glue, manifest, scene index and chunk files, with headers that
    /// make the page cross-origin isolated.
    #[test]
    fn web_page_pack_ships_the_scene_chunks_and_isolation_headers() -> Result<()> {
        let dir = page_project("web-page", PAGE)?;
        let out = dir.path().join("dist");
        package_with(
            dir.path(),
            &args_for(dir.path(), &out, true),
            &Fake::new(dir.path()),
        )?;
        let files = list_files(&out)?;
        for want in [
            "index.html",
            "single/game.js",
            "single/game.wasm",
            "regia-web-package.json",
            "regia-web-scene.json",
            "host/_headers",
            "host/nginx.conf",
        ] {
            assert!(files.iter().any(|f| f == want), "{want} missing from {files:?}");
        }
        let chunks: Vec<&String> = files.iter().filter(|f| f.starts_with("packs/")).collect();
        assert!(!chunks.is_empty());
        // Only chunk files ship, each named after its cooked file's hash and small enough for hosts
        // with a file size limit.
        for chunk in &chunks {
            let (_, number) = chunk.rsplit_once(".c").context("chunk name")?;
            assert!(
                number.len() == 5 && number.bytes().all(|b| b.is_ascii_digit()),
                "{chunk}"
            );
            assert!(std::fs::metadata(out.join(chunk))?.len() <= 256 * 1024, "{chunk}");
        }
        assert!(chunks.iter().any(|f| f.starts_with("packs/beach-")));
        assert!(chunks.iter().any(|f| f.starts_with("packs/rocks-")));

        let manifest = manifest_of(&out)?;
        let role = |path: &str| {
            let file = manifest.files.iter().find(|f| f.path == path);
            file.map(|f| f.role.clone()).context(path.to_owned())
        };
        assert_eq!(role("regia-web-scene.json")?, FileRole::EagerPack);
        let eager: Vec<&str> = manifest
            .files
            .iter()
            .filter(|f| f.role == FileRole::EagerPack && f.path.starts_with("packs/"))
            .map(|f| f.path.as_str())
            .collect();
        let index = std::fs::read_to_string(out.join("regia-web-scene.json"))?;
        let startup: Vec<String> = regia_asset::web::WebPageScene::parse(&index)?
            .startup_chunk_files()
            .into_iter()
            .map(|name| format!("packs/{name}"))
            .collect();
        assert_eq!(eager, startup, "only the startup set's chunks load first");
        let published = std::fs::read(out.join("regia-web-package.json"))?;
        let (build, _) = regia_asset::web::WebPageScene::parse_published(&published, index.as_bytes())?;
        assert_eq!(build, manifest.build_id, "a page reads the manifest it fetched");
        assert!(eager.len() < chunks.len() && eager.iter().all(|f| f.contains("/beach-")));
        assert_eq!(
            manifest.packs.iter().map(|p| &p.path).collect::<Vec<_>>(),
            chunks,
            "the manifest names every chunk"
        );

        let scene: serde_json::Value = serde_json::from_str(&index)?;
        assert_eq!(scene["schema"], "regia.web_scene/1");
        assert_eq!(scene["scene"], PAGE_SCENE);
        assert_eq!(scene["startup"], serde_json::json!([PAGE_SCENE, PAGE_SAND]));

        // The headers file, as a host reads it: every file can load into an isolated page.
        let rules = web::parse_headers_file(&std::fs::read_to_string(out.join("host/_headers"))?)?;
        for path in files.iter().map(|f| format!("/{f}")).chain(["/".to_owned()]) {
            let headers = web::headers_for(&rules, &path);
            for (name, value) in [
                ("cross-origin-opener-policy", "same-origin"),
                ("cross-origin-embedder-policy", "require-corp"),
                ("cross-origin-resource-policy", "same-origin"),
                ("x-content-type-options", "nosniff"),
            ] {
                assert_eq!(
                    headers.get(name).map(String::as_str),
                    Some(value),
                    "{path} {name}"
                );
            }
            // Hosts that join repeated headers would send a list no browser accepts.
            let mut names = std::collections::BTreeSet::new();
            for (name, _) in rules.iter().filter(|r| r.matches(&path)).flat_map(|r| &r.headers) {
                assert!(names.insert(name), "{path}: {name} set by two rules");
            }
        }
        let cache = |path: &str| web::headers_for(&rules, path).get("cache-control").cloned();
        assert_eq!(cache("/").as_deref(), Some("no-cache"));
        assert_eq!(cache("/regia-web-scene.json").as_deref(), Some("no-cache"));
        assert!(cache(&format!("/{}", chunks[0])).is_some_and(|c| c.contains("immutable")));
        let nginx = std::fs::read_to_string(out.join("host/nginx.conf"))?;
        assert!(nginx.contains("add_header Cross-Origin-Embedder-Policy \"require-corp\" always;"));

        // The same inputs build the same package.
        let again = dir.path().join("again");
        package_with(
            dir.path(),
            &args_for(dir.path(), &again, true),
            &Fake::new(dir.path()),
        )?;
        assert_eq!(snapshot(&out)?, snapshot(&again)?);
        assert!(leftovers(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn web_page_pack_refusals_leave_no_output() -> Result<()> {
        for (page, code) in [
            (
                PAGE.replace("beach.level.ron", "none.level.ron"),
                "web_page_scene_missing",
            ),
            (
                PAGE.replace("assets/textures/", "assets/sounds/"),
                "web_page_invalid",
            ),
            (
                PAGE.replace("cooked/beach.fpak", "cooked/none.fpak"),
                "web_page_pack_missing",
            ),
            (
                PAGE.replace("cooked/beach.fpak", "../beach.fpak"),
                "web_config_invalid",
            ),
            (
                PAGE.replace("cooked/beach.fpak", "cooked/rocks.vgpack"),
                "web_config_invalid",
            ),
            (
                PAGE.replace("name = \"beach\"", "name = \"a/b\""),
                "web_config_invalid",
            ),
            (format!("{PAGE}threads = true\n"), "web_config_invalid"),
        ] {
            let dir = page_project("web-page-refused", &page)?;
            let out = dir.path().join("dist");
            let error = package_with(
                dir.path(),
                &args_for(dir.path(), &out, true),
                &Fake::new(dir.path()),
            )
            .expect_err(code);
            assert!(error.to_string().contains(code), "want {code}: {error}");
            assert!(
                code != "web_page_scene_missing" || error.to_string().contains("does not pack level files"),
                "{error}"
            );
            assert!(!out.exists());
            assert!(leftovers(dir.path())?.is_empty());
        }
        Ok(())
    }

    /// A package without `[web.page]` keeps its headers: isolation would block a game's sign-in popups.
    #[test]
    fn a_package_without_a_page_scene_is_not_isolated() -> Result<()> {
        let dir = project("web-no-page", "")?;
        let out = dir.path().join("dist");
        package_with(
            dir.path(),
            &args_for(dir.path(), &out, true),
            &Fake::new(dir.path()),
        )?;
        let rules = web::parse_headers_file(&std::fs::read_to_string(out.join("host/_headers"))?)?;
        let headers = web::headers_for(&rules, "/index.html");
        assert!(!headers.contains_key("cross-origin-embedder-policy"));
        assert!(!out.join("regia-web-scene.json").exists());
        Ok(())
    }

    /// `RealTools::cargo_build` passes the four ADR-10354
    /// `--remap-path-prefix` flags on the `cargo rustc --` tail after `--max-memory`, so an
    /// external game checkout or a build with `RUSTFLAGS` set keeps host paths out of the wasm
    /// (ADR-11666).
    #[cfg(unix)]
    #[test]
    fn cargo_build_passes_adr_10354_path_remaps_after_max_memory() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        const CHILD_ENV: &str = "REGIA_WEB_TEST_CARGO_BUILD_CHILD";
        const WORKSPACE_ENV: &str = "REGIA_WEB_TEST_WORKSPACE";
        const TARGET_ENV: &str = "REGIA_WEB_TEST_TARGET";
        const ARGV_OUT_ENV: &str = "REGIA_WEB_TEST_ARGV_OUT";

        if std::env::var_os(CHILD_ENV).is_none() {
            let root = regia_test_utils::TempDir::new("web-remap-argv");
            let home = root.path().join("builder-home");
            let cargo_home = root.path().join("cargo-home");
            let workspace = root.path().join("game-workspace");
            let target_dir = root.path().join("custom-target");
            let argv_out = root.path().join("argv.txt");
            for dir in [&home, &cargo_home, &workspace, &target_dir] {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(
                workspace.join("Cargo.toml"),
                "[package]\nname = \"game\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"cdylib\"]\n",
            )?;
            let fake_cargo = root.path().join("fake-cargo.sh");
            std::fs::write(
                &fake_cargo,
                "#!/bin/sh\n\
                 if [ \"$1\" = \"locate-project\" ]; then\n\
                     printf '%s/Cargo.toml\\n' \"$REGIA_WEB_TEST_WORKSPACE\"\n\
                     exit 0\n\
                 fi\n\
                 printf '%s\\n' \"$@\" > \"$REGIA_WEB_TEST_ARGV_OUT\"\n\
                 printf '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"game\",\"crate_types\":[\"cdylib\"]},\"filenames\":[\"%s/game.wasm\"]}\\n' \"$REGIA_WEB_TEST_TARGET\"\n",
            )?;
            std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))?;
            let test_name = format!(
                "{}::cargo_build_passes_adr_10354_path_remaps_after_max_memory",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", &test_name, "--nocapture"])
                .env(CHILD_ENV, "1")
                .env("CARGO", &fake_cargo)
                .env("HOME", &home)
                .env("CARGO_HOME", &cargo_home)
                .env("CARGO_TARGET_DIR", &target_dir)
                .env(WORKSPACE_ENV, &workspace)
                .env(TARGET_ENV, &target_dir)
                .env(ARGV_OUT_ENV, &argv_out)
                .env(
                    "RUSTFLAGS",
                    "--remap-path-prefix=/home/private-user/work=/builder -C opt-level=s",
                )
                .output()?;
            assert!(
                output.status.success(),
                "child test failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let workspace = PathBuf::from(std::env::var_os(WORKSPACE_ENV).context("workspace env")?);
        let target_dir = PathBuf::from(std::env::var_os(TARGET_ENV).context("target env")?);
        let argv_out = PathBuf::from(std::env::var_os(ARGV_OUT_ENV).context("argv_out env")?);
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME env")?);
        let cargo_home = PathBuf::from(std::env::var_os("CARGO_HOME").context("CARGO_HOME env")?);

        let artifact = RealTools.cargo_build(
            &workspace,
            &workspace,
            "game",
            "game",
            "web-release",
            512 * web::MIB,
        )?;
        assert_eq!(artifact, target_dir.join("game.wasm"));

        let argv: Vec<String> = std::fs::read_to_string(&argv_out)?
            .lines()
            .map(str::to_owned)
            .collect();
        let dash_pos = argv
            .iter()
            .position(|arg| arg == "--")
            .context("cargo rustc argv must contain `--`")?;
        let tail = &argv[dash_pos + 1..];
        let expected_tail = vec![
            "-C".to_owned(),
            format!("link-arg=--max-memory={}", 512 * web::MIB),
            format!("--remap-path-prefix={}={}", home.display(), "/builder"),
            format!("--remap-path-prefix={}={}", cargo_home.display(), "/cargo"),
            format!("--remap-path-prefix={}={}", workspace.display(), "/regia"),
            format!("--remap-path-prefix={}={}", target_dir.display(), "/target"),
        ];
        assert_eq!(
            tail,
            expected_tail.as_slice(),
            "cargo rustc -- tail must carry --max-memory followed by the four ADR-10354 remaps"
        );
        Ok(())
    }

    /// `regia-web-package.json` must not copy raw `RUSTFLAGS` containing
    /// host paths into `toolchain.rustflags` (ADR-11666).
    #[test]
    fn manifest_rustflags_omit_host_paths_from_env() -> Result<()> {
        const CHILD_ENV: &str = "REGIA_WEB_TEST_RUSTFLAGS_CHILD";
        const PRIVATE_HOME: &str = "/home/private-user/secret-checkout";
        const PRIVATE_LIB: &str = "/srv/private-builder/libs";

        if std::env::var_os(CHILD_ENV).is_none() {
            let test_name = format!(
                "{}::manifest_rustflags_omit_host_paths_from_env",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", &test_name, "--nocapture"])
                .env(CHILD_ENV, "1")
                .env(
                    "RUSTFLAGS",
                    format!("--remap-path-prefix={PRIVATE_HOME}=/builder -L {PRIVATE_LIB} -C opt-level=s"),
                )
                .output()?;
            assert!(
                output.status.success(),
                "child test failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let dir = project("web-rustflags-privacy", "")?;
        let out = dir.path().join("dist");
        package_with(
            dir.path(),
            &args_for(dir.path(), &out, true),
            &Fake::new(dir.path()),
        )?;
        let raw = std::fs::read_to_string(out.join(web::MANIFEST_FILE))?;
        assert!(
            !raw.contains(PRIVATE_HOME) && !raw.contains(PRIVATE_LIB) && !raw.contains("private-user"),
            "manifest JSON leaked host path from RUSTFLAGS:\n{raw}"
        );
        let manifest = web::parse_manifest(&raw)?;
        assert_eq!(
            manifest.toolchain.rustflags,
            format!("-C link-arg=--max-memory={}", 512 * web::MIB)
        );
        Ok(())
    }

    /// With `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` set, cargo ignores
    /// `--config target.*.rustflags` and the `cargo rustc --` tail reaches only the final
    /// cdylib, so engine and crates.io rlibs would keep build-machine `file!()` paths in the wasm
    /// (ADR-11832). A shipping build must hand the inherited flags plus the four ADR-10354 remaps
    /// to every rustc invocation through `CARGO_ENCODED_RUSTFLAGS` (which also keeps spaces inside
    /// a flag intact), and keep the `--config` route only when neither variable is set.
    #[cfg(unix)]
    #[test]
    fn cargo_build_remaps_reach_dependencies_under_rustflags_env() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        const CHILD_ENV: &str = "REGIA_WEB_TEST_DEP_REMAP_CHILD";
        const WORKSPACE_ENV: &str = "REGIA_WEB_TEST_WORKSPACE";
        const TARGET_ENV: &str = "REGIA_WEB_TEST_TARGET";
        const ARGV_OUT_ENV: &str = "REGIA_WEB_TEST_ARGV_OUT";
        const ENV_OUT_ENV: &str = "REGIA_WEB_TEST_ENV_OUT";
        const UNSET: &str = "<unset>";

        if std::env::var_os(CHILD_ENV).is_none() {
            let root = regia_test_utils::TempDir::new("web-remap-deps");
            let home = root.path().join("builder-home");
            let cargo_home = root.path().join("cargo-home");
            let workspace = root.path().join("game-workspace");
            let target_dir = root.path().join("custom-target");
            for dir in [&home, &cargo_home, &workspace, &target_dir] {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(
                workspace.join("Cargo.toml"),
                "[package]\nname = \"game\"\nversion = \"0.1.0\"\n[lib]\ncrate-type = [\"cdylib\"]\n",
            )?;
            let fake_cargo = root.path().join("fake-cargo.sh");
            std::fs::write(
                &fake_cargo,
                "#!/bin/sh\n\
                 if [ \"$1\" = \"locate-project\" ]; then\n\
                     printf '%s/Cargo.toml\\n' \"$REGIA_WEB_TEST_WORKSPACE\"\n\
                     exit 0\n\
                 fi\n\
                 printf '%s\\n' \"$@\" > \"$REGIA_WEB_TEST_ARGV_OUT\"\n\
                 if [ \"${CARGO_ENCODED_RUSTFLAGS+set}\" = set ]; then\n\
                     printf '%s' \"$CARGO_ENCODED_RUSTFLAGS\" > \"$REGIA_WEB_TEST_ENV_OUT\"\n\
                 else\n\
                     printf '<unset>' > \"$REGIA_WEB_TEST_ENV_OUT\"\n\
                 fi\n\
                 printf '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"game\",\"crate_types\":[\"cdylib\"]},\"filenames\":[\"%s/game.wasm\"]}\\n' \"$REGIA_WEB_TEST_TARGET\"\n",
            )?;
            std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))?;
            let test_name = format!(
                "{}::cargo_build_remaps_reach_dependencies_under_rustflags_env",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let remaps = [
                format!("--remap-path-prefix={}=/builder", home.display()),
                format!("--remap-path-prefix={}=/cargo", cargo_home.display()),
                format!("--remap-path-prefix={}=/regia", workspace.display()),
                format!("--remap-path-prefix={}=/target", target_dir.display()),
            ];
            let with_remaps = |inherited: &[&str]| -> String {
                inherited
                    .iter()
                    .map(|flag| (*flag).to_owned())
                    .chain(remaps.iter().cloned())
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            };
            // (case, RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS, expected child CARGO_ENCODED_RUSTFLAGS,
            // whether `--config` may carry the remaps).
            let cases = [
                (
                    "rustflags",
                    Some("-C opt-level=s  --cfg web_custom"),
                    None,
                    with_remaps(&["-C", "opt-level=s", "--cfg", "web_custom"]),
                    false,
                ),
                (
                    "encoded-wins",
                    Some("-C ignored-because-encoded-is-set"),
                    Some("-L\u{1f}/tmp/my libs\u{1f}-Copt-level=z"),
                    with_remaps(&["-L", "/tmp/my libs", "-Copt-level=z"]),
                    false,
                ),
                ("encoded-empty", None, Some(""), with_remaps(&[]), false),
                ("neither", None, None, UNSET.to_owned(), true),
            ];
            for (case, rustflags, encoded, expected_env, config_route) in cases {
                let argv_out = root.path().join(format!("argv-{case}.txt"));
                let env_out = root.path().join(format!("env-{case}.txt"));
                let mut command = Command::new(std::env::current_exe()?);
                command
                    .args(["--exact", &test_name, "--nocapture"])
                    .env(CHILD_ENV, "1")
                    .env("CARGO", &fake_cargo)
                    .env("HOME", &home)
                    .env("CARGO_HOME", &cargo_home)
                    .env("CARGO_TARGET_DIR", &target_dir)
                    .env(WORKSPACE_ENV, &workspace)
                    .env(TARGET_ENV, &target_dir)
                    .env(ARGV_OUT_ENV, &argv_out)
                    .env(ENV_OUT_ENV, &env_out)
                    .env_remove("RUSTFLAGS")
                    .env_remove("CARGO_ENCODED_RUSTFLAGS");
                if let Some(value) = rustflags {
                    command.env("RUSTFLAGS", value);
                }
                if let Some(value) = encoded {
                    command.env("CARGO_ENCODED_RUSTFLAGS", value);
                }
                let output = command.output()?;
                assert!(
                    output.status.success(),
                    "case {case}: child test failed:\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let child_env = std::fs::read_to_string(&env_out)?;
                assert_eq!(
                    child_env.split('\u{1f}').collect::<Vec<_>>(),
                    expected_env.split('\u{1f}').collect::<Vec<_>>(),
                    "case {case}: cargo's CARGO_ENCODED_RUSTFLAGS must carry the inherited flags \
                     followed by the four ADR-10354 remaps so dependency crates are remapped too"
                );
                let argv: Vec<String> = std::fs::read_to_string(&argv_out)?
                    .lines()
                    .map(str::to_owned)
                    .collect();
                let dash = argv.iter().position(|a| a == "--").context("-- separator")?;
                let config = argv[..dash]
                    .windows(2)
                    .find_map(|pair| (pair[0] == "--config").then_some(pair[1].as_str()));
                if config_route {
                    let config = config.context("neither variable set: shipping --config")?;
                    for remap in &remaps {
                        assert!(config.contains(remap.as_str()), "case {case}: {config}");
                    }
                } else {
                    assert!(
                        config.is_none(),
                        "case {case}: cargo ignores --config rustflags when RUSTFLAGS or \
                         CARGO_ENCODED_RUSTFLAGS is set: {argv:?}"
                    );
                }
                // The final cdylib keeps its own tail remaps either way.
                assert_eq!(
                    &argv[dash + 1..],
                    std::iter::once("-C".to_owned())
                        .chain(std::iter::once(format!(
                            "link-arg=--max-memory={}",
                            512 * web::MIB
                        )))
                        .chain(remaps.iter().cloned())
                        .collect::<Vec<_>>()
                        .as_slice(),
                    "case {case}"
                );
            }
            return Ok(());
        }

        let workspace = PathBuf::from(std::env::var_os(WORKSPACE_ENV).context("workspace env")?);
        let target_dir = PathBuf::from(std::env::var_os(TARGET_ENV).context("target env")?);
        let artifact = RealTools.cargo_build(
            &workspace,
            &workspace,
            "game",
            "game",
            "web-release",
            512 * web::MIB,
        )?;
        assert_eq!(artifact, target_dir.join("game.wasm"));
        Ok(())
    }

    /// ADR-11832: environment rustflags follow cargo's precedence (encoded list first, empty
    /// encoded means no flags, else whitespace-split `RUSTFLAGS`), and the shipping value appends
    /// the four remaps after them so a host flag never overrides the remaps.
    #[test]
    fn env_rustflags_follow_cargo_precedence_and_append_remaps() -> Result<()> {
        use std::ffi::OsString;
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(env_rustflags(None, None)?, None);
        assert_eq!(
            env_rustflags(None, os("  -C opt-level=s\t--cfg x "))?,
            Some(vec![
                "-C".into(),
                "opt-level=s".into(),
                "--cfg".into(),
                "x".into()
            ])
        );
        assert_eq!(
            env_rustflags(os("-L\u{1f}/tmp/a b"), os("-C ignored"))?,
            Some(vec!["-L".into(), "/tmp/a b".into()])
        );
        assert_eq!(env_rustflags(os(""), os("-C ignored"))?, Some(Vec::new()));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let error =
                env_rustflags(None, Some(OsString::from_vec(vec![0xff]))).expect_err("non-UTF-8 RUSTFLAGS");
            assert!(error.to_string().starts_with("web_rustflags_invalid"), "{error}");
        }
        let roots = RemapRoots {
            home: Some(Path::new("/home/alice")),
            cargo_home: None,
            workspace: Path::new("/srv/games/my-game"),
            target_dir: Path::new("/tmp/target"),
        };
        assert_eq!(
            shipping_encoded_rustflags(vec!["-Copt-level=z".into()], &roots),
            [
                "-Copt-level=z",
                "--remap-path-prefix=/home/alice=/builder",
                "--remap-path-prefix=/srv/games/my-game=/regia",
                "--remap-path-prefix=/tmp/target=/target",
            ]
            .join("\u{1f}")
        );
        Ok(())
    }

    #[test]
    fn cargo_build_args_include_four_remaps_and_shipping_config() -> Result<()> {
        let roots = RemapRoots {
            home: Some(Path::new("/home/alice")),
            cargo_home: Some(Path::new("/home/alice/.cargo")),
            workspace: Path::new("/srv/games/my-game"),
            target_dir: Path::new("/models/target"),
        };
        let shipping = cargo_build_args("game", "web-release", 512 * web::MIB, true, &roots);
        let dash = shipping.iter().position(|a| a == "--").context("-- separator")?;
        assert_eq!(
            &shipping[dash + 1..],
            &[
                "-C",
                "link-arg=--max-memory=536870912",
                "--remap-path-prefix=/home/alice=/builder",
                "--remap-path-prefix=/home/alice/.cargo=/cargo",
                "--remap-path-prefix=/srv/games/my-game=/regia",
                "--remap-path-prefix=/models/target=/target",
            ]
        );
        // Shipping also passes target.wasm32-unknown-unknown.rustflags for dependency crates.
        let cfg = shipping
            .windows(2)
            .find_map(|pair| (pair[0] == "--config").then_some(pair[1].as_str()))
            .context("shipping --config")?;
        assert!(
            cfg.starts_with("target.wasm32-unknown-unknown.rustflags=["),
            "{cfg}"
        );
        for needle in [
            "--remap-path-prefix=/home/alice=/builder",
            "--remap-path-prefix=/home/alice/.cargo=/cargo",
            "--remap-path-prefix=/srv/games/my-game=/regia",
            "--remap-path-prefix=/models/target=/target",
        ] {
            assert!(cfg.contains(needle), "missing {needle} in {cfg}");
        }
        // Development keeps the four tail remaps without adding a dependency-invalidating --config.
        let dev = cargo_build_args("game", "dev", 512 * web::MIB, false, &roots);
        assert!(!dev.iter().any(|a| a == "--config"), "{dev:?}");
        let dev_dash = dev.iter().position(|a| a == "--").context("-- separator")?;
        assert_eq!(&dev[dev_dash + 1..], &shipping[dash + 1..]);
        Ok(())
    }
}
