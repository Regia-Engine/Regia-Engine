// SPDX-License-Identifier: MPL-2.0
//! `downstream-check`'s default run: a project made by `regia new` builds against this checkout
//! the way a user's game does (ADR-14840).
//!
//! Steps, each its own `downstream-check <step>:` line:
//!
//! 1. `generate`: `regia new` writes a project (`--template`, `blank` by default) into a scratch
//!    directory outside the engine checkout, depending on this checkout by path.
//! 2. `check`: `cargo check -p <game>` in that project, with its own target directory. The game
//!    crate gains a probe binary whose constant assertion fails to compile unless the engine was
//!    built with its vendored wgpu-hal and naga, so a missing root `[patch.crates-io]` table fails the
//!    check on every target, cross targets included. `--target x86_64-pc-windows-msvc` (any
//!    `*-windows-msvc` triple) runs `cargo xwin check`.
//! 3. `doctor`: `regia doctor --platform project --json` reports no failed check.
//! 4. `upgrade`: a copy of the project without the root patch table and without the root
//!    `.cargo/config.toml` `[env]` table goes through `regia upgrade-project --write`; both must be
//!    back afterwards, and the copy must pass `check` again.
//!
//! The scratch directory (project, copy and target) is deleted at the end unless `--keep`. With
//! `--seed DIR` the target directory starts from `DIR` (a reflink copy, or `DIR` moved in where the
//! file system has no reflinks) and goes back there at the end for the next run.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};

use crate::downstream_check;

/// The project name `regia new` is given; also its directory and crate-name stem.
pub const PROJECT_NAME: &str = "downstream_game";

/// The probe binary's file under the game crate.
pub const PROBE_PATH: &str = "src/bin/regia_vendored_probe.rs";

/// Per vendored crate, the text the probe's failed assertion prints and the code the `check` step
/// reports when it finds that text in cargo's output.
pub const PROBE_MESSAGES: [(&str, &str); 2] = [
    (
        "regia_vendored_probe: the engine was built with upstream wgpu-hal",
        "vendored_wgpu_hal_missing: the build took upstream wgpu-hal",
    ),
    (
        "regia_vendored_probe: the engine was built with upstream naga",
        "vendored_naga_missing: the build took upstream naga",
    ),
];

/// The probe binary: it compiles only when the engine was built with its vendored wgpu-hal and naga.
pub const PROBE_SOURCE: &str = "// SPDX-License-Identifier: MIT-0\n\
//! Compiles only when the engine was built with its vendored wgpu-hal and naga (`cargo xtask downstream-check`):\n\
//! the root `[patch.crates-io]` table of this project reached the build.\n\
const _: () = assert!(\n    \
regia::render::pipeline_cache::vendored_wgpu_hal(),\n    \
\"regia_vendored_probe: the engine was built with upstream wgpu-hal; is the root [patch.crates-io] table missing?\"\n\
);\n\
const _: () = assert!(\n    \
regia::render::pipeline_cache::vendored_naga(),\n    \
\"regia_vendored_probe: the engine was built with upstream naga; is the root [patch.crates-io] table missing?\"\n\
);\n\
\n\
fn main() {}\n";

/// Options for `downstream-check`.
///
/// No argument group of its own: the flattened scratch-game options already carry the group
/// clap names after the struct (`Args`), and two groups of one name fail the command build.
#[derive(Debug, clap::Args)]
#[group(skip)]
pub struct Args {
    /// The scratch-game options; `--target`, `--build`, `--out`, `--engine` and `--dry-run` also
    /// apply to the generated project.
    #[command(flatten)]
    pub scratch: downstream_check::Args,
    /// Build the scratch games of `--mode` instead of a generated project.
    #[arg(long)]
    pub scratch_games: bool,
    /// The `regia new` template of the generated project.
    #[arg(long, default_value = "blank")]
    pub template: String,
    /// Keep the scratch directory (project, upgraded copy, target) and print its path.
    #[arg(long)]
    pub keep: bool,
    /// The `regia` executable; `<target>/debug/regia` of this checkout when omitted, built first
    /// when missing.
    #[arg(long)]
    pub regia: Option<PathBuf>,
    /// A target directory to start from (reflink copy, or moved in); the run leaves its target here.
    #[arg(long)]
    pub seed: Option<PathBuf>,
    /// Free space the scratch directory's file system needs before anything is written, in GiB.
    #[arg(long, default_value_t = 20)]
    pub min_free_gib: u64,
}

/// Runs the scratch games (`--scratch-games`) or the generated-project check.
///
/// # Errors
///
/// A failed step (`downstream_check_failed: <steps>`), too little free space
/// (`downstream_disk_low`), an engine that is not a local path (`downstream_engine_invalid`), or IO.
pub fn run(args: &Args, root: &Path) -> Result<()> {
    if args.scratch_games {
        return downstream_check::run(&args.scratch, root);
    }
    let engine = match &args.scratch.engine {
        None => root.to_path_buf(),
        Some(text) => match downstream_check::EngineRef::parse(text)? {
            downstream_check::EngineRef::Path(dir) => dir,
            downstream_check::EngineRef::Git { .. } => {
                bail!(
                    "downstream_engine_invalid: the generated project takes a local engine path; use --scratch-games for git:"
                )
            }
        },
    };
    let engine = std::path::absolute(&engine).context("the engine path")?;
    let parent = match &args.scratch.out {
        Some(dir) => std::path::absolute(dir).context("the --out path")?,
        None => std::env::temp_dir(),
    };
    let scratch = parent.join(format!("regia-downstream-{}", std::process::id()));
    if scratch.starts_with(&engine) {
        println!(
            "downstream-check: warning: {} is inside the engine checkout; its .cargo/config.toml applies to the project",
            scratch.display()
        );
    }
    let regia = regia_executable(args, root)?;
    let plan = Plan {
        engine,
        scratch,
        regia,
        template: args.template.clone(),
        target: args.scratch.target.clone(),
        build: args.scratch.build,
    };
    if args.scratch.dry_run {
        for line in plan.describe() {
            println!("downstream-check: {line}");
        }
        return Ok(());
    }
    std::fs::create_dir_all(&parent).with_context(|| format!("creating {}", parent.display()))?;
    match available_kib(&parent) {
        Some(kib) if kib < args.min_free_gib.saturating_mul(1024 * 1024) => bail!(
            "downstream_disk_low: {} has {} GiB free, {} GiB needed (--min-free-gib)",
            parent.display(),
            kib / (1024 * 1024),
            args.min_free_gib
        ),
        Some(_) => {}
        None => println!(
            "downstream-check: free space of {} unknown (no df); going on",
            parent.display()
        ),
    }
    let guard = ScratchDir {
        path: plan.scratch.clone(),
        keep: args.keep,
    };
    std::fs::create_dir_all(&plan.scratch).with_context(|| format!("creating {}", plan.scratch.display()))?;
    if let Some(seed) = &args.seed {
        seed_target(seed, &plan.target_dir());
    }
    let failed = plan.run_steps();
    if let Some(seed) = &args.seed
        && plan.target_dir().is_dir()
    {
        refresh_seed(&plan.target_dir(), seed);
    }
    let failed = failed?;
    drop(guard);
    if !failed.is_empty() {
        bail!("downstream_check_failed: {}", failed.join(", "));
    }
    println!("downstream-check: OK");
    Ok(())
}

/// Deletes the scratch directory when dropped, unless kept.
struct ScratchDir {
    path: PathBuf,
    keep: bool,
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if self.keep {
            println!("downstream-check: kept {}", self.path.display());
        } else if let Err(err) = std::fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            println!(
                "downstream-check: warning: could not delete {}: {err}",
                self.path.display()
            );
        }
    }
}

/// What one generated-project run uses.
struct Plan {
    engine: PathBuf,
    scratch: PathBuf,
    regia: PathBuf,
    template: String,
    target: Option<String>,
    build: bool,
}

impl Plan {
    fn project(&self) -> PathBuf {
        self.scratch.join(PROJECT_NAME)
    }

    fn upgraded(&self) -> PathBuf {
        self.scratch.join("upgraded").join(PROJECT_NAME)
    }

    fn target_dir(&self) -> PathBuf {
        self.scratch.join("target")
    }

    /// The `--dry-run` lines.
    fn describe(&self) -> Vec<String> {
        let (program, check) = cargo_check_args(self.target.as_deref(), self.build);
        vec![
            format!(
                "generate: {} new {PROJECT_NAME} --template {} --path {} --engine-source path:{}",
                self.regia.display(),
                self.template,
                self.scratch.display(),
                self.engine.display()
            ),
            format!(
                "check: {program} {} -p <game> --target-dir {}",
                check.join(" "),
                self.target_dir().display()
            ),
            format!(
                "doctor: {} doctor --platform project --json --project <project>",
                self.regia.display()
            ),
            format!(
                "upgrade: {} upgrade-project --write --project {}, then check again",
                self.regia.display(),
                self.upgraded().display()
            ),
        ]
    }

    /// Runs the steps in order; returns the names of the failed ones. A failed `generate` stops
    /// the run.
    fn run_steps(&self) -> Result<Vec<&'static str>> {
        let _span =
            tracing::info_span!("xtask::downstream_project", template = self.template.as_str()).entered();
        let mut failed = Vec::new();
        let project = self.project();
        let mut new = Command::new(&self.regia);
        new.arg("new")
            .arg(PROJECT_NAME)
            .args(["--template", &self.template, "--path"])
            .arg(&self.scratch)
            .arg(format!("--engine-source=path:{}", self.engine.display()));
        let output = run_command("generate", &mut new)?;
        if !output.status.success() {
            println!("downstream-check generate: FAIL ({})", output.status);
            failed.push("generate");
            return Ok(failed);
        }
        let game = game_crate(&project)?;
        write_probe(&game.dir)?;
        println!(
            "downstream-check generate: OK ({} in {})",
            game.name,
            project.display()
        );

        if self.check(&project, &game.name, "check")? {
            println!("downstream-check check: OK (vendored wgpu-hal and naga)");
        } else {
            failed.push("check");
        }

        let mut doctor = Command::new(&self.regia);
        doctor
            .args(["doctor", "--platform", "project", "--json", "--project"])
            .arg(&project);
        let output = run_command("doctor", &mut doctor)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        match doctor_failures(&stdout) {
            Ok(codes) if codes.is_empty() => println!("downstream-check doctor: OK"),
            Ok(codes) => {
                println!("downstream-check doctor: FAIL ({})", codes.join(", "));
                failed.push("doctor");
            }
            Err(err) => {
                println!(
                    "downstream-check doctor: FAIL ({err:#}; exit {})\n{stdout}",
                    output.status
                );
                failed.push("doctor");
            }
        }

        if self.upgrade_round_trip(&project, &game)? {
            println!("downstream-check upgrade: OK");
        } else {
            failed.push("upgrade");
        }
        Ok(failed)
    }

    /// `cargo check` (or `cargo xwin check`) of `package` in `project`; prints the step result.
    fn check(&self, project: &Path, package: &str, step: &str) -> Result<bool> {
        let (program, args) = cargo_check_args(self.target.as_deref(), self.build);
        let mut command = Command::new(cargo());
        if let Some(program) = program.strip_prefix("cargo ") {
            command.arg(program);
        }
        // Its own target directory, never CARGO_TARGET_DIR: the project builds with its own
        // `.cargo/config.toml` rustflags, and Cargo names an artifact the same with and without
        // them, so a shared directory would overwrite the engine workspace's copies.
        command
            .current_dir(project)
            .env_remove("CARGO_TARGET_DIR")
            .args(&args)
            .args(["-p", package, "--target-dir"])
            .arg(self.target_dir());
        let output = run_command(step, &mut command)?;
        if output.status.success() {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let missing: Vec<&str> = PROBE_MESSAGES
            .iter()
            .filter(|(message, _)| stderr.contains(message))
            .map(|(_, code)| *code)
            .collect();
        if missing.is_empty() {
            println!("downstream-check {step}: FAIL (cargo {})", output.status);
        } else {
            println!("downstream-check {step}: FAIL ({})", missing.join("; "));
        }
        Ok(false)
    }

    /// Copies the project, removes its root patch table and `[env]` table, runs
    /// `regia upgrade-project --write` and checks that both are back and the copy builds.
    fn upgrade_round_trip(&self, project: &Path, game: &GameCrate) -> Result<bool> {
        let copy = self.upgraded();
        copy_tree(project, &copy)?;
        let manifest_path = copy.join("Cargo.toml");
        let manifest = std::fs::read_to_string(&manifest_path)?;
        let (stripped, had_patch) = strip_table(&manifest, "patch.crates-io");
        std::fs::write(&manifest_path, stripped)?;
        let config_path = copy.join(".cargo").join("config.toml");
        let config = std::fs::read_to_string(&config_path).unwrap_or_default();
        let (stripped, had_env) = strip_table(&config, "env");
        if config_path.exists() {
            std::fs::write(&config_path, stripped)?;
        }
        if !had_patch || !had_env {
            println!(
                "downstream-check upgrade: FAIL (the generated project lacks {}{})",
                if had_patch { "" } else { "[patch.crates-io] " },
                if had_env {
                    ""
                } else {
                    "[env] in .cargo/config.toml"
                }
            );
            return Ok(false);
        }
        let mut upgrade = Command::new(&self.regia);
        upgrade
            .args(["upgrade-project", "--write", "--project"])
            .arg(&copy);
        let output = run_command("upgrade", &mut upgrade)?;
        if !output.status.success() {
            println!(
                "downstream-check upgrade: FAIL (regia upgrade-project {})",
                output.status
            );
            return Ok(false);
        }
        let manifest = std::fs::read_to_string(&manifest_path)?;
        let config = std::fs::read_to_string(&config_path).unwrap_or_default();
        let missing = upgrade_missing(&manifest, &config);
        if !missing.is_empty() {
            println!(
                "downstream-check upgrade: FAIL (still missing after --write: {})",
                missing.join(", ")
            );
            return Ok(false);
        }
        self.check(&copy, &game.name, "upgrade")
    }
}

/// The program and arguments of the `check` step for `target`: `cargo xwin check` for an MSVC
/// triple, `cargo check` otherwise (`build` instead of `check` with `--build`).
pub fn cargo_check_args(target: Option<&str>, build: bool) -> (&'static str, Vec<String>) {
    let verb = if build { "build" } else { "check" }.to_owned();
    match target {
        Some(triple) if triple.ends_with("-windows-msvc") => {
            ("cargo xwin", vec![verb, "--target".to_owned(), triple.to_owned()])
        }
        Some(triple) => ("cargo", vec![verb, "--target".to_owned(), triple.to_owned()]),
        None => ("cargo", vec![verb]),
    }
}

/// The `cargo` this xtask runs under.
fn cargo() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

/// Runs `command`, printing it first and its stderr after a failure.
fn run_command(step: &str, command: &mut Command) -> Result<Output> {
    println!("downstream-check {step}: {command:?}");
    let output = command
        .output()
        .with_context(|| format!("running {:?}", command.get_program()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(60).collect();
        for line in tail.into_iter().rev() {
            println!("  | {line}");
        }
    }
    Ok(output)
}

/// The `regia` executable: `--regia`, else this checkout's debug build (built when missing).
fn regia_executable(args: &Args, root: &Path) -> Result<PathBuf> {
    if let Some(path) = &args.regia {
        return std::path::absolute(path).context("the --regia path");
    }
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let exe = target
        .join("debug")
        .join(format!("regia{}", std::env::consts::EXE_SUFFIX));
    if !exe.is_file() && !args.scratch.dry_run {
        let status = Command::new(cargo())
            .current_dir(root)
            .args(["build", "-p", "regia_cli", "--bin", "regia"])
            .status()
            .context("running cargo build -p regia_cli")?;
        if !status.success() {
            bail!("downstream_check_failed: cargo build -p regia_cli --bin regia ({status})");
        }
    }
    Ok(exe)
}

/// The game crate of a generated project.
#[derive(Debug, PartialEq, Eq)]
pub struct GameCrate {
    /// The package name (`cargo check -p`).
    pub name: String,
    /// Its directory.
    pub dir: PathBuf,
}

/// The project's game crate: the `game` workspace member, or the root package of a one-crate
/// project.
///
/// # Errors
///
/// A manifest that does not parse or names no package.
pub fn game_crate(project: &Path) -> Result<GameCrate> {
    let root: toml::Table = read_toml(&project.join("Cargo.toml"))?;
    let has_game_member = root
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .is_some_and(|members| members.iter().any(|m| m.as_str() == Some("game")));
    let dir = if has_game_member {
        project.join("game")
    } else {
        project.to_path_buf()
    };
    let manifest = if dir == project {
        root
    } else {
        read_toml(&dir.join("Cargo.toml"))?
    };
    let Some(name) = manifest
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
    else {
        bail!(
            "downstream_check_failed: {} names no package",
            dir.join("Cargo.toml").display()
        );
    };
    Ok(GameCrate {
        name: name.to_owned(),
        dir,
    })
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Writes [`PROBE_SOURCE`] into the game crate at [`PROBE_PATH`].
///
/// # Errors
///
/// IO.
pub fn write_probe(game_dir: &Path) -> Result<()> {
    let path = game_dir.join(PROBE_PATH);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&path, PROBE_SOURCE).with_context(|| format!("writing {}", path.display()))
}

/// `text` without the TOML table `[header]` (its header line and every line up to the next table
/// header); also whether it was there. Comment lines directly above the header go with it.
pub fn strip_table(text: &str, header: &str) -> (String, bool) {
    let wanted = format!("[{header}]");
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|line| line.trim() == wanted) else {
        return (text.to_owned(), false);
    };
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |at| start + 1 + at);
    let mut first = start;
    while first > 0 && lines[first - 1].trim_start().starts_with('#') {
        first -= 1;
    }
    let mut out: Vec<&str> = lines[..first].to_vec();
    out.extend_from_slice(&lines[end..]);
    let mut joined = out.join("\n");
    if text.ends_with('\n') {
        joined.push('\n');
    }
    (joined, true)
}

/// What an upgraded project still lacks: `patch.crates-io.<crate>` for naga and wgpu-hal in the
/// root manifest, and `env.<key>` for each engine `CXXFLAGS` key in `.cargo/config.toml`.
pub fn upgrade_missing(manifest: &str, config: &str) -> Vec<String> {
    let mut missing = Vec::new();
    let manifest: toml::Table = toml::from_str(manifest).unwrap_or_default();
    let patches = manifest
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(toml::Value::as_table);
    for name in ["naga", "wgpu-hal"] {
        if patches.and_then(|p| p.get(name)).is_none() {
            missing.push(format!("patch.crates-io.{name}"));
        }
    }
    let config: toml::Table = toml::from_str(config).unwrap_or_default();
    let env = config.get("env").and_then(toml::Value::as_table);
    for (triple, _) in regia_templates::ENGINE_CXXFLAGS {
        let key = regia_templates::engine_cxxflags_key(triple);
        if env.and_then(|e| e.get(&key)).is_none() {
            missing.push(format!("env.{key}"));
        }
    }
    missing
}

/// The codes of a `regia doctor --json` report that keep it from passing: the `failed` ones, then
/// each `incomplete` check that was required, as `<code> (could not run)`.
///
/// # Errors
///
/// Output that is not a doctor report.
pub fn doctor_failures(stdout: &str) -> Result<Vec<String>> {
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).context("doctor --json output")?;
    if report["kind"] != "regia_doctor" {
        bail!("not a regia_doctor report");
    }
    let Some(failed) = report["failed"].as_array() else {
        bail!("the doctor report has no failed list");
    };
    let not_run = report["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|check| check["status"] == "incomplete" && check["required"] != false)
        .map(|check| format!("{} (could not run)", check["code"].as_str().unwrap_or("?")));
    Ok(failed
        .iter()
        .map(|code| code.as_str().unwrap_or("?").to_owned())
        .chain(not_run)
        .collect())
}

/// Free space under `dir` in KiB from `df -Pk`; `None` without `df` or with output it cannot read.
fn available_kib(dir: &Path) -> Option<u64> {
    let output = Command::new("df").arg("-Pk").arg(dir).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_df_available(&String::from_utf8_lossy(&output.stdout))
}

/// The `Available` column (KiB) of `df -Pk` output's first data line.
pub fn parse_df_available(text: &str) -> Option<u64> {
    text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

/// Starts `target` from `seed`: a reflink copy (`cp --reflink=always`), or, on a file system
/// without reflinks, `seed` itself moved in (same file system). A missing seed leaves `target` to
/// build cold.
fn seed_target(seed: &Path, target: &Path) {
    if !seed.is_dir() {
        println!(
            "downstream-check: seed {} not there; building cold",
            seed.display()
        );
        return;
    }
    // One probe file first: on a file system without reflinks `cp -r --reflink=always` fails per
    // file, which costs as long as a warm check and prints a line for every file of the target.
    let reflinks = target.parent().is_some_and(|dir| reflinks_work(seed, dir));
    let status = reflinks.then(|| {
        Command::new("cp")
            .args(["-r", "--reflink=always"])
            .arg(seed)
            .arg(target)
            .stderr(Stdio::null())
            .status()
    });
    if matches!(status, Some(Ok(status)) if status.success()) {
        println!(
            "downstream-check: target seeded from {} (reflink)",
            seed.display()
        );
        return;
    }
    let _ = std::fs::remove_dir_all(target);
    match std::fs::rename(seed, target) {
        Ok(()) => println!("downstream-check: target seeded from {} (moved)", seed.display()),
        Err(err) => println!(
            "downstream-check: seed {} not usable ({err}); building cold",
            seed.display()
        ),
    }
}

/// Whether `cp --reflink=always` clones a file from `seed`'s file system into `dir`.
fn reflinks_work(seed: &Path, dir: &Path) -> bool {
    let from = seed.with_extension("reflink-probe");
    let to = dir.join(".reflink-probe");
    let cloned = std::fs::write(&from, b"reflink probe").is_ok()
        && Command::new("cp")
            .arg("--reflink=always")
            .arg(&from)
            .arg(&to)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    let _ = std::fs::remove_file(&from);
    let _ = std::fs::remove_file(&to);
    cloned
}

/// Moves the run's `target` to `seed` for the next run (same file system only). A failed run's
/// target is kept too: Cargo's fingerprints keep every target directory consistent.
fn refresh_seed(target: &Path, seed: &Path) {
    let old = seed.with_extension("old");
    let _ = std::fs::remove_dir_all(&old);
    if seed.exists() && std::fs::rename(seed, &old).is_err() {
        return;
    }
    match std::fs::rename(target, seed) {
        Ok(()) => {
            println!("downstream-check: seed {} refreshed", seed.display());
            let _ = std::fs::remove_dir_all(&old);
        }
        Err(err) => {
            println!("downstream-check: seed {} kept ({err})", seed.display());
            let _ = std::fs::rename(&old, seed);
        }
    }
}

/// Copies the files under `from` into `to`, skipping `target/`.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let source = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if name != "target" {
                copy_tree(&source, &to.join(&name))?;
            }
        } else if kind.is_file() {
            std::fs::copy(&source, to.join(&name))
                .with_context(|| format!("copying {}", source.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `blank` template written the way `regia new` substitutes it, for an engine at `engine`.
    fn render_template(template: &str, dir: &Path, engine: &str) -> Result<()> {
        let Some(files) = regia_templates::template_files(template) else {
            bail!("no template {template}");
        };
        for (path, body) in files {
            let text = body
                .replace("{{engine_line}}", "0.0")
                .replace("{{engine}}", engine)
                .replace("{{crate_name}}", PROJECT_NAME)
                .replace("{{name}}", PROJECT_NAME)
                .replace("{{id}}", "com.example.downstream_game");
            let out = dir.join(path);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(out, text)?;
        }
        Ok(())
    }

    /// The game crate of a multi-crate template is its `game` member; the one-crate `quick`
    /// template's is the root package. The probe lands in the game crate's `src/bin`.
    #[test]
    fn the_game_crate_and_its_probe_follow_the_template() -> Result<()> {
        let dir = regia_test_utils::unique_temp_dir("downstream-game-crate");
        let blank = dir.join("blank");
        render_template("blank", &blank, "/engine")?;
        let game = game_crate(&blank)?;
        assert_eq!(game.dir, blank.join("game"));
        assert_eq!(game.name, PROJECT_NAME);
        write_probe(&game.dir)?;
        let probe = std::fs::read_to_string(blank.join("game").join(PROBE_PATH))?;
        assert!(probe.contains("vendored_wgpu_hal()"), "{probe}");
        for (message, _) in PROBE_MESSAGES {
            assert!(PROBE_SOURCE.contains(message), "{message}");
        }

        let quick = dir.join("quick");
        render_template("quick", &quick, "/engine")?;
        assert_eq!(game_crate(&quick)?.dir, quick);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// KIF-0142: the probe covers both vendored crates, each with its own message, so a build that
    /// takes only one of them from crates.io is reported under that crate's code.
    #[test]
    fn kib_project_generated_build_the_probe_covers_hal_and_naga() {
        for (call, krate) in [("vendored_wgpu_hal()", "wgpu-hal"), ("vendored_naga()", "naga")] {
            assert!(PROBE_SOURCE.contains(call), "no {call} in:\n{PROBE_SOURCE}");
            assert!(
                PROBE_SOURCE.contains(&format!(
                    "regia_vendored_probe: the engine was built with upstream {krate}"
                )),
                "no message for {krate} in:\n{PROBE_SOURCE}"
            );
        }
    }

    /// Stripping the generated root manifest's patch table removes the header, its entries and
    /// the comment above it, and keeps the rest; the stripped manifest fails the upgrade check and
    /// the template's own manifest passes it.
    #[test]
    fn stripping_the_patch_table_is_caught_by_the_upgrade_assertion() -> Result<()> {
        let Some(files) = regia_templates::template_files("blank") else {
            bail!("no blank template");
        };
        let Some((_, manifest)) = files.iter().find(|(path, _)| *path == "Cargo.toml") else {
            bail!("blank has no Cargo.toml");
        };
        let manifest = manifest.replace("{{engine}}", "/engine");
        let config = regia_templates::PATH_REMAP_CONFIG;
        assert_eq!(upgrade_missing(&manifest, config), Vec::<String>::new());

        let (stripped, found) = strip_table(&manifest, "patch.crates-io");
        assert!(found);
        assert!(!stripped.contains("[patch"), "{stripped}");
        assert!(!stripped.contains("vendor/naga"), "{stripped}");
        assert!(stripped.contains("[profile.shipping]"), "{stripped}");
        toml::from_str::<toml::Table>(&stripped)?;
        assert_eq!(
            upgrade_missing(&stripped, config),
            ["patch.crates-io.naga", "patch.crates-io.wgpu-hal"]
        );

        let (no_env, found) = strip_table(config, "env");
        assert!(no_env.contains("[target.x86_64-unknown-linux-gnu]"), "{no_env}");
        assert!(found);
        let missing = upgrade_missing(&manifest, &no_env);
        assert_eq!(
            missing.len(),
            regia_templates::ENGINE_CXXFLAGS.len(),
            "{missing:?}"
        );
        assert!(
            missing.iter().all(|key| key.starts_with("env.CXXFLAGS_")),
            "{missing:?}"
        );

        let (same, found) = strip_table("[package]\nname = \"x\"\n", "env");
        assert!(!found);
        assert_eq!(same, "[package]\nname = \"x\"\n");
        Ok(())
    }

    /// A table in the middle keeps the tables after it.
    #[test]
    fn strip_table_stops_at_the_next_header() {
        let text = "[a]\nx = 1\n# about b\n[b]\ny = 2\n\n[c]\nz = 3\n";
        let (out, found) = strip_table(text, "b");
        assert!(found);
        assert_eq!(out, "[a]\nx = 1\n[c]\nz = 3\n");
    }

    #[test]
    fn doctor_failures_read_the_report() -> Result<()> {
        let ok = r#"{"schema":1,"kind":"regia_doctor","ok":true,"failed":[],"checks":[]}"#;
        assert!(doctor_failures(ok)?.is_empty());
        let bad = r#"{"schema":1,"kind":"regia_doctor","ok":false,"failed":["engine_patch_table_missing"]}"#;
        assert_eq!(doctor_failures(bad)?, ["engine_patch_table_missing"]);
        let gap = r#"{"schema":1,"kind":"regia_doctor","ok":false,"failed":[],"checks":[
            {"status":"incomplete","code":"ram_unreadable"},
            {"status":"incomplete","code":"rustup_missing","required":false}]}"#;
        assert_eq!(doctor_failures(gap)?, ["ram_unreadable (could not run)"]);
        assert!(doctor_failures("error: no project").is_err());
        assert!(doctor_failures(r#"{"kind":"other","failed":[]}"#).is_err());
        Ok(())
    }

    /// The options build a valid clap command (unique argument and group names).
    #[test]
    fn the_options_build_a_command() {
        use clap::Args as _;
        Args::augment_args(clap::Command::new("downstream-check")).debug_assert();
    }

    #[test]
    fn msvc_targets_check_through_xwin() {
        assert_eq!(cargo_check_args(None, false), ("cargo", vec!["check".to_owned()]));
        let (program, args) = cargo_check_args(Some("x86_64-pc-windows-msvc"), false);
        assert_eq!(program, "cargo xwin");
        assert_eq!(args, ["check", "--target", "x86_64-pc-windows-msvc"]);
        let (program, args) = cargo_check_args(Some("aarch64-linux-android"), true);
        assert_eq!(program, "cargo");
        assert_eq!(args, ["build", "--target", "aarch64-linux-android"]);
    }

    #[test]
    fn df_available_column_is_read() {
        let text = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n\
                    /dev/nvme0n1p2  1921724696 954718864 869322476      53% /\n";
        assert_eq!(parse_df_available(text), Some(869_322_476));
        assert_eq!(parse_df_available("Filesystem\n"), None);
        assert_eq!(parse_df_available(""), None);
    }
}
