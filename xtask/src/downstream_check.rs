// SPDX-License-Identifier: MPL-2.0
//! `downstream-check`: a game crate outside the engine workspace builds against the engine
//! (ADR-12561).
//!
//! Cargo applies `[patch]` only from the root manifest of a build, so a game that depends on the
//! engine by path or git does not get the engine's `[patch.crates-io]` table unless its own root
//! repeats it. Three scratch games are written under `--out`, each its own workspace:
//!
//! - `plain`: no patch table. Cargo takes upstream `naga` and `wgpu-hal`, and `regia_render`'s build
//!   script stops the build with `engine_patch_table_missing` and the fix (ADR-14772); the check
//!   passes when cargo fails with that marker (on wasm32, where the check does not apply, when it
//!   builds).
//! - `opt-out`: no patch table, `regia`'s `upstream-wgpu-hal` feature on. The engine must compile on
//!   the upstream crates (the calls into the vendored wgpu-hal are compiled out).
//! - `patched`: the root patch table the `regia new` templates carry, built from the engine's own
//!   `[patch.crates-io]`.
//!
//! The scratch game prints `regia::render::pipeline_cache::vendored_wgpu_hal()` and `vendored_naga()`;
//! with `--build` for the host target the binary runs and both must be `false` for `opt-out` and
//! `true` for `patched`. A cross target (for example `x86_64-pc-windows-msvc` from a Linux host) is compiled
//! only. Without an MSVC toolchain, blake3's build script fails looking for `ml64.exe`; setting
//! `CC_x86_64_pc_windows_msvc` to a path that does not exist makes it take its Rust intrinsics, and
//! the rest of the graph type-checks without a C compiler.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Which scratch games to write and build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// No root patch table (upstream naga and wgpu-hal): the build must fail with the fix.
    Plain,
    /// No root patch table, with `regia`'s `upstream-wgpu-hal` feature: the build must succeed.
    OptOut,
    /// The engine's patch table in the game's root, as the `regia new` templates write it.
    Patched,
    /// `plain`, `opt-out`, then `patched`.
    #[value(alias = "both")]
    All,
}

/// One scratch game: how its manifest takes the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Game {
    /// No patch table, default features.
    Plain,
    /// No patch table, the `upstream-wgpu-hal` feature.
    OptOut,
    /// The engine's patch table.
    Patched,
}

impl Game {
    /// The scratch directory and log name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::OptOut => "opt-out",
            Self::Patched => "patched",
        }
    }

    /// Whether cargo must succeed for `target` (the host when `None`): only a native `plain` build
    /// stops (wasm32 has no wgpu-hal and skips the check).
    pub fn builds(self, target: Option<&str>) -> bool {
        self != Self::Plain || target.is_some_and(|t| t.starts_with("wasm32"))
    }
}

/// The marker `regia_render`'s build script starts its failure with (`build_vendored.rs`).
pub const MISSING_PATCH_CODE: &str = "engine_patch_table_missing";

/// The fix lines the failure must carry besides the marker.
pub const FAILURE_FIX_LINES: &[&str] = &[
    "regia upgrade-project --write",
    "[patch.crates-io]",
    "upstream-wgpu-hal",
];

/// Whether a failed `plain` build's output is the patch-table failure with its fix.
pub fn is_patch_table_failure(output: &str) -> bool {
    output.contains(MISSING_PATCH_CODE) && FAILURE_FIX_LINES.iter().all(|line| output.contains(line))
}

/// Options for `downstream-check`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple; the host when omitted.
    #[arg(long)]
    pub target: Option<String>,
    /// The scratch games to build.
    #[arg(long, value_enum, default_value = "both")]
    pub mode: Mode,
    /// `cargo build` (and run the binary when the target is the host) instead of `cargo check`.
    #[arg(long)]
    pub build: bool,
    /// Scratch directory: one game per mode and their shared `target/` (CARGO_TARGET_DIR is ignored).
    /// Outside the engine checkout by default (`<temp>/regia-downstream-check`), so the engine's
    /// `.cargo/config.toml` does not apply to the games either.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// The engine the games depend on: this checkout when omitted, or `git:<url>#<rev>`.
    #[arg(long)]
    pub engine: Option<String>,
    /// Write the scratch games and print the cargo commands without running them.
    #[arg(long)]
    pub dry_run: bool,
}

/// Where the scratch games take the engine from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineRef {
    /// A local engine checkout.
    Path(PathBuf),
    /// A git repository at a tag, branch or commit (passed to cargo as `rev`).
    Git {
        /// Repository URL.
        url: String,
        /// The revision.
        rev: String,
    },
}

impl EngineRef {
    /// Parses `--engine`: `git:<url>#<rev>`, or a path.
    ///
    /// # Errors
    ///
    /// A `git:` value without `#<rev>`.
    pub fn parse(text: &str) -> Result<Self> {
        match text.strip_prefix("git:") {
            Some(rest) => {
                let Some((url, rev)) = rest
                    .rsplit_once('#')
                    .filter(|(u, r)| !u.is_empty() && !r.is_empty())
                else {
                    bail!("downstream_engine_invalid: expected git:<url>#<rev>, got {text}");
                };
                Ok(Self::Git {
                    url: url.to_owned(),
                    rev: rev.to_owned(),
                })
            }
            None => Ok(Self::Path(PathBuf::from(text))),
        }
    }

    /// The inline-table body naming `sub` (`crates/regia`, `vendor/naga`) in this engine.
    fn entry(&self, sub: &str) -> String {
        match self {
            Self::Path(root) => format!("path = {}", toml_string(&format!("{}/{sub}", slash(root)))),
            Self::Git { url, rev } => format!("git = {}, rev = {}", toml_string(url), toml_string(rev)),
        }
    }
}

/// `path` with `/` separators (Cargo accepts them on Windows; backslashes would need escaping).
fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// `text` as a TOML basic string.
fn toml_string(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// The crates a game's root must patch to build the engine's vendored copies: the entries of the
/// engine's `[patch.crates-io]` that no engine workspace dependency names by the same path (those
/// reach a game through the path dependency itself). Sorted `(crate, path in the engine)`.
///
/// # Errors
///
/// An engine manifest that does not parse, or a patch entry without a `path`.
pub fn engine_patches(engine_manifest: &str) -> Result<Vec<(String, String)>> {
    let table: toml::Table = toml::from_str(engine_manifest).context("the engine's Cargo.toml")?;
    let path_of = |value: &toml::Value| value.get("path").and_then(toml::Value::as_str).map(str::to_owned);
    let deps = table
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table);
    let mut out = Vec::new();
    let patches = table
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(toml::Value::as_table);
    for (name, value) in patches.into_iter().flatten() {
        let Some(path) = path_of(value) else {
            bail!("the engine's [patch.crates-io] {name} has no path");
        };
        if deps.and_then(|d| d.get(name)).and_then(path_of).as_deref() != Some(path.as_str()) {
            out.push((name.clone(), path));
        }
    }
    out.sort();
    Ok(out)
}

/// The scratch game's `Cargo.toml` for `game`.
pub fn game_manifest(engine: &EngineRef, patches: &[(String, String)], game: Game) -> String {
    let mut text = String::from(
        "# Written by `cargo xtask downstream-check` (ADR-12561): a game outside the engine workspace.\n\
         [package]\nname = \"regia_downstream_check\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n\
         # Its own workspace, so the engine's root patch table does not apply.\n[workspace]\n\n\
         [dependencies]\n",
    );
    let features = if game == Game::OptOut {
        ", features = [\"upstream-wgpu-hal\"]"
    } else {
        ""
    };
    text.push_str(&format!(
        "regia = {{ {}{features} }}\n",
        engine.entry("crates/regia")
    ));
    if game == Game::Patched {
        text.push_str("\n[patch.crates-io]\n");
        for (name, path) in patches {
            text.push_str(&format!("{name} = {{ {} }}\n", engine.entry(path)));
        }
    }
    text
}

/// The scratch game's `src/main.rs`: prints whether the engine was built with its vendored
/// wgpu-hal and naga.
pub const GAME_MAIN: &str = "// SPDX-License-Identifier: MIT-0\n\
//! Prints whether the engine was built with its vendored wgpu-hal and naga (`cargo xtask downstream-check`).\n\
fn main() {\n    \
println!(\"vendored_wgpu_hal={}\", regia::render::pipeline_cache::vendored_wgpu_hal());\n    \
println!(\"vendored_naga={}\", regia::render::pipeline_cache::vendored_naga());\n\
}\n";

/// The `<key>=` value (`vendored_wgpu_hal`, `vendored_naga`) a scratch game printed, or `None`.
pub fn reported_vendored(stdout: &str, key: &str) -> Option<bool> {
    stdout
        .lines()
        .find_map(|line| match line.trim().strip_prefix(key)?.strip_prefix('=')? {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
}

/// Writes the scratch games and builds each selected one.
///
/// # Errors
///
/// A cargo result other than the mode expects (a `plain` build that succeeds, or fails without the
/// patch-table message), a run whose reported crates disagree with its mode, or IO.
pub fn run(args: &Args, root: &Path) -> Result<()> {
    let engine = match &args.engine {
        Some(text) => EngineRef::parse(text)?,
        None => EngineRef::Path(root.to_path_buf()),
    };
    let engine = match engine {
        EngineRef::Path(dir) => EngineRef::Path(std::path::absolute(&dir).context("the engine path")?),
        git => git,
    };
    // A path engine's own patch table; a git engine is taken to carry this checkout's.
    let manifest_dir = match &engine {
        EngineRef::Path(dir) => dir.as_path(),
        EngineRef::Git { .. } => root,
    };
    let manifest_path = manifest_dir.join("Cargo.toml");
    let manifest = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let patches = engine_patches(&manifest)?;
    let out = match &args.out {
        Some(dir) => std::path::absolute(dir).context("the --out path")?,
        None => std::env::temp_dir().join("regia-downstream-check"),
    };
    if out.starts_with(root) {
        println!(
            "downstream-check: warning: {} is inside the engine checkout; its .cargo/config.toml applies to the games",
            out.display()
        );
    }
    let games: &[Game] = match args.mode {
        Mode::Plain => &[Game::Plain],
        Mode::OptOut => &[Game::OptOut],
        Mode::Patched => &[Game::Patched],
        Mode::All => &[Game::Plain, Game::OptOut, Game::Patched],
    };
    let host = args.target.is_none();
    let target_dir = out.join("target");
    let mut failed = Vec::new();
    for &game_kind in games {
        let name = game_kind.name();
        let patched = game_kind == Game::Patched;
        let _span = tracing::info_span!("xtask::downstream_check", mode = name).entered();
        let game = out.join(name);
        std::fs::create_dir_all(game.join("src")).with_context(|| format!("creating {}", game.display()))?;
        std::fs::write(
            game.join("Cargo.toml"),
            game_manifest(&engine, &patches, game_kind),
        )?;
        std::fs::write(game.join("src/main.rs"), GAME_MAIN)?;
        // The engine's tested versions; cargo drops the rows this game does not use.
        if let EngineRef::Path(engine_root) = &engine
            && let Ok(lock) = std::fs::read(engine_root.join("Cargo.lock"))
            && !game.join("Cargo.lock").exists()
        {
            std::fs::write(game.join("Cargo.lock"), lock)?;
        }
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        // Always its own target directory, never CARGO_TARGET_DIR: the games build without the
        // engine's `.cargo/config.toml` rustflags, and Cargo names an artifact the same with and
        // without them, so a shared directory overwrites the engine's dependencies with copies the
        // engine's own crates then fail to link against (E0308 between two `serde_json::Value`s).
        command
            .current_dir(&game)
            .env_remove("CARGO_TARGET_DIR")
            .arg(if args.build { "build" } else { "check" })
            .args(["--manifest-path", "Cargo.toml", "--target-dir"])
            .arg(&target_dir);
        if let Some(target) = &args.target {
            command.args(["--target", target]);
        }
        println!("downstream-check {name}: {command:?}");
        if args.dry_run {
            continue;
        }
        if !game_kind.builds(args.target.as_deref()) {
            // The build must stop in regia_render's build script with the marker and the fix.
            let output = command.output().context("running cargo")?;
            let stderr = String::from_utf8_lossy(&output.stderr);
            if output.status.success() {
                println!("downstream-check {name}: FAIL: cargo succeeded without the root patch table");
                failed.push(name);
            } else if is_patch_table_failure(&stderr) {
                println!("downstream-check {name}: OK (cargo failed with {MISSING_PATCH_CODE} and the fix)");
            } else {
                println!(
                    "downstream-check {name}: FAIL: cargo failed without {MISSING_PATCH_CODE}:\n{stderr}"
                );
                failed.push(name);
            }
            continue;
        }
        let status = command.status().context("running cargo")?;
        if !status.success() {
            println!("downstream-check {name}: FAIL (cargo {status})");
            failed.push(name);
            continue;
        }
        if args.build && host {
            let exe = target_dir
                .join("debug")
                .join(format!("regia_downstream_check{}", std::env::consts::EXE_SUFFIX));
            let output = Command::new(&exe)
                .output()
                .with_context(|| format!("running {}", exe.display()))?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let hal = reported_vendored(&stdout, "vendored_wgpu_hal");
            let naga = reported_vendored(&stdout, "vendored_naga");
            if hal == Some(patched) && naga == Some(patched) {
                println!("downstream-check {name}: vendored_wgpu_hal={patched} vendored_naga={patched}");
            } else {
                println!(
                    "downstream-check {name}: FAIL: vendored_wgpu_hal {hal:?}, vendored_naga {naga:?}, expected {patched} ({})",
                    stdout.trim()
                );
                failed.push(name);
                continue;
            }
        }
        println!("downstream-check {name}: OK");
    }
    if !failed.is_empty() {
        bail!("downstream_check_failed: {}", failed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The patch table a game needs is the engine's minus the entries an engine crate already names
    /// by the same path; the engine's own table gives its vendored egui, egui-wgpu, naga, wgpu-hal
    /// and winit (gilrs is named by path, so a game reaches it without a patch).
    #[test]
    fn engine_patches_skip_entries_the_workspace_names_by_path() -> Result<()> {
        let manifest = "[workspace.dependencies]\ngilrs = { path = \"vendor/gilrs\" }\nnaga = \"29\"\n\n\
                        [patch.crates-io]\nnaga = { path = \"vendor/naga\" }\ngilrs = { path = \"vendor/gilrs\" }\n";
        assert_eq!(
            engine_patches(manifest)?,
            vec![("naga".to_owned(), "vendor/naga".to_owned())]
        );
        let engine = engine_patches(include_str!("../../Cargo.toml"))?;
        let names: Vec<&str> = engine.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["egui", "egui-wgpu", "naga", "wgpu-hal", "winit"]);
        Ok(())
    }

    /// The plain game has no patch table; the patched one points every entry at the same engine as
    /// its `regia` dependency, for a path (Windows separators included) and for a git revision.
    #[test]
    fn game_manifests_follow_the_engine_reference() -> Result<()> {
        let patches = vec![
            ("naga".to_owned(), "vendor/naga".to_owned()),
            ("wgpu-hal".to_owned(), "vendor/wgpu-hal".to_owned()),
        ];
        let engine = EngineRef::Path(PathBuf::from(r"C:\work\engine"));
        let plain = game_manifest(&engine, &patches, Game::Plain);
        assert!(!plain.contains("[patch"), "{plain}");
        assert!(
            plain.contains("regia = { path = \"C:/work/engine/crates/regia\" }"),
            "{plain}"
        );
        let opt_out: toml::Table = toml::from_str(&game_manifest(&engine, &patches, Game::OptOut))?;
        assert!(!opt_out.contains_key("patch"), "{opt_out:?}");
        assert_eq!(
            opt_out["dependencies"]["regia"]["features"]
                .as_array()
                .map(Vec::as_slice),
            Some([toml::Value::String("upstream-wgpu-hal".to_owned())].as_slice())
        );
        let patched: toml::Table = toml::from_str(&game_manifest(&engine, &patches, Game::Patched))?;
        assert_eq!(
            patched["patch"]["crates-io"]["wgpu-hal"]["path"].as_str(),
            Some("C:/work/engine/vendor/wgpu-hal")
        );
        assert!(patched.contains_key("workspace"));

        let git = EngineRef::parse("git:https://example.invalid/engine.git#v0.8.1")?;
        let patched: toml::Table = toml::from_str(&game_manifest(&git, &patches, Game::Patched))?;
        assert_eq!(patched["dependencies"]["regia"]["rev"].as_str(), Some("v0.8.1"));
        assert_eq!(
            patched["patch"]["crates-io"]["naga"]["git"].as_str(),
            Some("https://example.invalid/engine.git")
        );
        assert!(EngineRef::parse("git:https://example.invalid/engine.git").is_err());
        Ok(())
    }

    #[test]
    fn the_reported_value_is_read_from_the_game_output() {
        let key = "vendored_wgpu_hal";
        assert_eq!(reported_vendored("x\nvendored_wgpu_hal=true\n", key), Some(true));
        assert_eq!(reported_vendored("vendored_wgpu_hal=false", key), Some(false));
        assert_eq!(reported_vendored("vendored_wgpu_hal=maybe", key), None);
        assert_eq!(reported_vendored("", key), None);
        let both = "vendored_wgpu_hal=true\nvendored_naga=false\n";
        assert_eq!(reported_vendored(both, "vendored_naga"), Some(false));
        assert_eq!(reported_vendored("vendored_naga_x=true", "vendored_naga"), None);
    }

    /// ADR-14772: only a native `plain` game must fail, and only the build script's own message
    /// (marker and fix) counts as the expected failure.
    #[test]
    fn plain_games_expect_the_patch_table_failure() {
        assert!(!Game::Plain.builds(None));
        assert!(!Game::Plain.builds(Some("x86_64-pc-windows-msvc")));
        assert!(Game::Plain.builds(Some("wasm32-unknown-unknown")));
        assert!(Game::OptOut.builds(None) && Game::Patched.builds(None));
        let message = "error: failed to run custom build command for `regia_render`\n\
                       engine_patch_table_missing: this build takes wgpu-hal and naga from crates.io\n\
                       regia upgrade-project --write\n[patch.crates-io]\nfeatures = [\"upstream-wgpu-hal\"]\n";
        assert!(is_patch_table_failure(message));
        assert!(!is_patch_table_failure("error[E0308]: mismatched types"));
        assert!(!is_patch_table_failure("engine_patch_table_missing"));
    }
}
