// SPDX-License-Identifier: MPL-2.0
//! `regia build-env`: the variables and `--config` values `regia package` adds to the game's cargo
//! build, printed for a game that builds and packages with its own scripts (ADR-14831). The values
//! come from [`super::package_build_env`], the function the package build itself calls.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use serde_json::{Value, json};

use super::{BuildEnv, Profile, cargo_workspace_root, package_build_env};
use crate::commands::build_profile;
use crate::manifest::Manifest;

/// How `regia build-env` prints the variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum EnvFormat {
    /// `NAME=value` lines, unquoted (a `.env` file, `env $(…)` in a script that controls the values).
    #[default]
    Kv,
    /// `export NAME='value'` lines for `eval "$(regia build-env --format sh)"`.
    Sh,
    /// `$env:NAME = 'value'` lines for `regia build-env --format ps1 | Invoke-Expression`.
    Ps1,
    /// `NAME=value` lines for `>> "$GITHUB_ENV"` (a value with a line break uses the delimiter form).
    Github,
    /// One JSON object (`env`, `config`, `cargo_args`), as `--json`.
    Json,
    /// The `--config` arguments only, one per line (`--config`, then its value), for `mapfile` or
    /// a PowerShell array.
    Args,
}

/// Arguments of `regia build-env`.
#[derive(Debug, Clone, Args)]
pub struct BuildEnvArgs {
    /// Project directory (contains `Regia.toml`).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Build profile: `shipping`, `release` (the shipping identity and path remaps for a game built
    /// with `cargo build --release`), `dev`, or a `[profiles.<name>]` entry of `Regia.toml`.
    #[arg(long, default_value = "shipping")]
    pub profile: String,
    /// Target triple of the build (default: this host). Apple targets add the deployment target.
    #[arg(long)]
    pub target: Option<String>,
    /// Output format.
    #[arg(long, value_enum, default_value_t = EnvFormat::Kv)]
    pub format: EnvFormat,
    /// Also print the `--config` values `regia package` passes (path remaps, the engine's shipping
    /// profile): as `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` in the variable formats, as arguments in
    /// `args` and `json`.
    #[arg(long)]
    pub with_config: bool,
    /// Print one JSON object (`--format json`); a failure prints `{"ok": false, "error": …}`.
    #[arg(long)]
    pub json: bool,
}

impl BuildEnvArgs {
    /// The format in effect: `--json` wins over `--format`.
    pub fn effective_format(&self) -> EnvFormat {
        if self.json { EnvFormat::Json } else { self.format }
    }
}

/// The build environment of `args`: what the package build of the same project, profile and target
/// would set ([`package_build_env`]), with `release` derived from `shipping`.
pub(crate) fn resolve(args: &BuildEnvArgs) -> Result<BuildEnv> {
    let project_dir = args.project.canonicalize().with_context(|| {
        format!(
            "build_env_project_missing: project directory {} not found",
            args.project.display()
        )
    })?;
    let workspace = cargo_workspace_root(&project_dir)?;
    resolve_in(&project_dir, &workspace, &args.profile, args.target.as_deref())
}

/// [`resolve`] for a known cargo workspace (tests pass a fixture workspace).
pub(crate) fn resolve_in(
    project_dir: &Path,
    workspace: &Path,
    profile: &str,
    target: Option<&str>,
) -> Result<BuildEnv> {
    let manifest = Manifest::load(project_dir)
        .with_context(|| format!("build_env_manifest_invalid: {}", project_dir.display()))?;
    if profile == "release" {
        // `cargo build --release` uses the workspace's own release profile: no shipping profile
        // values, the shipping identity labelled `release`.
        let mut env = package_build_env(project_dir, workspace, Profile::Shipping, target)?;
        env.profile_config.clear();
        for (name, value) in &mut env.env {
            if *name == "REGIA_BUILD_PROFILE" {
                *value = "release".to_string();
            }
        }
        return Ok(env);
    }
    let resolved = build_profile::resolve(&manifest, profile)
        .map_err(|error| anyhow::anyhow!("build_env_profile_unknown: {error:#}"))?;
    package_build_env(project_dir, workspace, resolved.cargo, target)
}

/// The `--config` arguments of `env` (`--config`, value, …), in the package build's order.
pub(crate) fn cargo_args(env: &BuildEnv) -> Vec<String> {
    env.remap
        .iter()
        .chain(&env.profile_config)
        .flat_map(|value| ["--config".to_string(), value.clone()])
        .collect()
}

/// The triple and the flags of a `target.<triple>.rustflags=["a", "b"]` `--config` value.
pub(super) fn remap_flags(remap: &str) -> Result<(&str, Vec<String>)> {
    let (key, list) = remap
        .split_once('=')
        .context("build_env_config_not_env: remap value without `=`")?;
    let triple = key
        .strip_prefix("target.")
        .and_then(|rest| rest.strip_suffix(".rustflags"))
        .context("build_env_config_not_env: remap key is not target.<triple>.rustflags")?;
    let flags = toml::from_str::<toml::Table>(&format!("v = {list}"))
        .ok()
        .and_then(|table| table.get("v").and_then(toml::Value::as_array).cloned())
        .context("build_env_config_not_env: remap flags are not a TOML string array")?
        .iter()
        .map(|flag| flag.as_str().map(str::to_string))
        .collect::<Option<_>>()
        .context("build_env_config_not_env: remap flags are not strings")?;
    Ok((triple, flags))
}

/// `target.<triple>.rustflags=["a", "b"]` as cargo's `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` pair
/// (space-separated flags). A flag with whitespace (a path with a space) has no faithful
/// space-separated form and is refused with `build_env_config_not_env`.
fn remap_as_env(remap: &str) -> Result<(String, String)> {
    let (triple, flags) = remap_flags(remap)?;
    if let Some(flag) = flags.iter().find(|flag| flag.chars().any(char::is_whitespace)) {
        bail!(
            "build_env_config_not_env: `{flag}` has whitespace, which CARGO_TARGET_*_RUSTFLAGS cannot \
             carry; use `--format args` (cargo --config arguments) or `--format json` instead"
        );
    }
    let name = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        triple
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            })
            .collect::<String>()
    );
    Ok((name, flags.join(" ")))
}

/// The variable pairs printed for `env`: its variables, then (`with_config`) the remap as
/// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`.
fn printed_pairs(env: &BuildEnv, with_config: bool) -> Result<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = env
        .env
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect();
    if with_config && let Some(remap) = &env.remap {
        pairs.push(remap_as_env(remap)?);
    }
    Ok(pairs)
}

/// `value` in POSIX shell single quotes.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// `value` in a PowerShell single-quoted string.
fn ps1_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The JSON object of `env` (`--json`, `--format json`).
pub(crate) fn json_value(env: &BuildEnv, profile: &str, target: Option<&str>) -> Value {
    json!({
        "ok": true,
        "profile": profile,
        "target": target,
        "env": env.env.iter().map(|(name, value)| json!({"name": name, "value": value})).collect::<Vec<_>>(),
        "config": env.remap.iter().chain(&env.profile_config).collect::<Vec<_>>(),
        "cargo_args": cargo_args(env),
    })
}

/// The text `regia build-env` prints for `env` in `format` (not `json`).
pub(crate) fn render(env: &BuildEnv, format: EnvFormat, with_config: bool) -> Result<String> {
    let mut out = String::new();
    if format == EnvFormat::Args {
        for arg in cargo_args(env) {
            out.push_str(&arg);
            out.push('\n');
        }
        return Ok(out);
    }
    for (name, value) in printed_pairs(env, with_config)? {
        let line = match format {
            EnvFormat::Kv => format!("{name}={value}"),
            EnvFormat::Sh => format!("export {name}={}", sh_quote(&value)),
            EnvFormat::Ps1 => format!("$env:{name} = {}", ps1_quote(&value)),
            EnvFormat::Github if value.contains('\n') => {
                format!("{name}<<REGIA_BUILD_ENV_EOF\n{value}\nREGIA_BUILD_ENV_EOF")
            }
            EnvFormat::Github => format!("{name}={value}"),
            EnvFormat::Json | EnvFormat::Args => unreachable!("handled above"),
        };
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

/// The note printed on stderr when `--with-config` meets a variable format and the build also
/// needs the engine's shipping profile, which has no environment form a custom profile can use.
fn profile_config_note(env: &BuildEnv) -> Option<String> {
    if env.profile_config.is_empty() {
        return None;
    }
    let table: Vec<String> = env
        .profile_config
        .iter()
        .filter_map(|value| value.strip_prefix("profile.shipping."))
        .map(|line| line.replacen('=', " = ", 1))
        .collect();
    Some(format!(
        "note: the workspace has no [profile.shipping]; `regia package` passes the engine's values as \
         --config. Add this table to the workspace Cargo.toml (or use `--format args`):\n[profile.shipping]\n{}",
        table.join("\n")
    ))
}

/// `regia build-env` without `--json`: prints the variables on stdout.
pub fn run(args: &BuildEnvArgs) -> Result<()> {
    let env = resolve(args)?;
    let format = args.effective_format();
    if format == EnvFormat::Json {
        println!("{}", json_value(&env, &args.profile, args.target.as_deref()));
        return Ok(());
    }
    print!("{}", render(&env, format, args.with_config)?);
    if args.with_config
        && format != EnvFormat::Args
        && let Some(note) = profile_config_note(&env)
    {
        eprintln!("{note}");
    }
    Ok(())
}

/// `regia build-env --json`: the one JSON object (ADR-7217).
pub fn run_json(args: &BuildEnvArgs) -> Result<Value> {
    let env = resolve(args)?;
    Ok(json_value(&env, &args.profile, args.target.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::build_profile::ResolvedProfile;
    use crate::commands::package::cargo_build_call;

    const TRIPLES: [&str; 3] = [
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
    ];

    fn workspace_root() -> Result<PathBuf> {
        Ok(Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()?)
    }

    fn shipping() -> ResolvedProfile {
        ResolvedProfile {
            name: "shipping".to_string(),
            cargo: Profile::Shipping,
            spec: None,
            server: false,
        }
    }

    fn fixed(darwin: bool) -> BuildEnv {
        let mut env = vec![
            ("REGIA_GIT_HASH", "abc1234".to_string()),
            ("REGIA_BUILD_VERSION", "0.3.0".to_string()),
            ("REGIA_BUILD_PROFILE", "shipping".to_string()),
        ];
        if darwin {
            env.push(("MACOSX_DEPLOYMENT_TARGET", "13.0".to_string()));
        }
        BuildEnv {
            env,
            remap: Some(
                r#"target.x86_64-unknown-linux-gnu.rustflags=["--remap-path-prefix=/w=/build"]"#.to_string(),
            ),
            profile_config: vec!["profile.shipping.lto=\"fat\"".to_string()],
        }
    }

    #[test]
    fn every_format_prints_the_same_pairs() -> Result<()> {
        let env = fixed(true);
        assert_eq!(
            render(&env, EnvFormat::Kv, false)?,
            "REGIA_GIT_HASH=abc1234\nREGIA_BUILD_VERSION=0.3.0\nREGIA_BUILD_PROFILE=shipping\nMACOSX_DEPLOYMENT_TARGET=13.0\n"
        );
        assert_eq!(
            render(&env, EnvFormat::Sh, false)?.lines().next(),
            Some("export REGIA_GIT_HASH='abc1234'")
        );
        assert_eq!(
            render(&env, EnvFormat::Ps1, false)?.lines().last(),
            Some("$env:MACOSX_DEPLOYMENT_TARGET = '13.0'")
        );
        assert_eq!(
            render(&env, EnvFormat::Github, false)?,
            render(&env, EnvFormat::Kv, false)?
        );
        assert_eq!(
            render(&env, EnvFormat::Args, false)?,
            "--config\ntarget.x86_64-unknown-linux-gnu.rustflags=[\"--remap-path-prefix=/w=/build\"]\n--config\nprofile.shipping.lto=\"fat\"\n"
        );
        let json = json_value(&env, "shipping", Some("aarch64-apple-darwin"));
        assert_eq!(json["env"].as_array().map(Vec::len), Some(4));
        assert_eq!(json["env"][3]["name"], "MACOSX_DEPLOYMENT_TARGET");
        assert_eq!(json["cargo_args"].as_array().map(Vec::len), Some(4));
        Ok(())
    }

    #[test]
    fn quoting_and_with_config_lines() -> Result<()> {
        let mut env = fixed(false);
        env.env[1].1 = "it's\nmulti".to_string();
        let sh = render(&env, EnvFormat::Sh, false)?;
        assert!(sh.contains(r"export REGIA_BUILD_VERSION='it'\''s"), "{sh}");
        let ps1 = render(&env, EnvFormat::Ps1, false)?;
        assert!(ps1.contains("$env:REGIA_BUILD_VERSION = 'it''s"), "{ps1}");
        let github = render(&env, EnvFormat::Github, false)?;
        assert!(
            github.contains("REGIA_BUILD_VERSION<<REGIA_BUILD_ENV_EOF\nit's\nmulti\nREGIA_BUILD_ENV_EOF\n"),
            "{github}"
        );
        let kv = render(&fixed(false), EnvFormat::Kv, true)?;
        assert!(
            kv.ends_with("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS=--remap-path-prefix=/w=/build\n"),
            "{kv}"
        );
        assert!(profile_config_note(&fixed(false)).is_some_and(|note| note.contains("lto = \"fat\"")));
        let mut spaced = fixed(false);
        spaced.remap = Some(r#"target.x.rustflags=["--remap-path-prefix=/my dir=/build"]"#.to_string());
        let err = render(&spaced, EnvFormat::Kv, true)
            .err()
            .map(|e| format!("{e:#}"));
        assert!(err.is_some_and(|e| e.starts_with("build_env_config_not_env:")));
        Ok(())
    }

    /// `regia build-env` prints exactly the variables and `--config` values of `regia package`'s
    /// shipping build, for the Linux, Windows and macOS triples.
    #[test]
    fn shipping_env_matches_the_package_build_call() -> Result<()> {
        let root = workspace_root()?;
        let sample = root.join("samples/sim_bridge");
        if !sample.join("Regia.toml").is_file() {
            eprintln!("skipped: this tree has no samples/sim_bridge (a source export)");
            return Ok(());
        }
        let workspace = cargo_workspace_root(&sample)?;
        for triple in TRIPLES {
            let printed = resolve_in(&sample, &workspace, "shipping", Some(triple))?;
            let call = cargo_build_call(&sample, "sim_bridge", &shipping(), Some(triple))?;
            assert_eq!(call.env, printed.env, "{triple}");
            let names: Vec<&str> = printed.env.iter().map(|(name, _)| *name).collect();
            let mut expected = vec!["REGIA_GIT_HASH", "REGIA_BUILD_VERSION", "REGIA_BUILD_PROFILE"];
            if triple.contains("-apple-darwin") {
                expected.push("MACOSX_DEPLOYMENT_TARGET");
            }
            assert_eq!(names, expected, "{triple}");
            let args = cargo_args(&printed);
            assert!(printed.remap.is_some(), "{triple}: shipping remaps paths");
            assert!(
                call.args
                    .windows(args.len())
                    .any(|window| window == args.as_slice()),
                "{triple}: {args:?} not in {:?}",
                call.args
            );
        }
        let mac = render(
            &resolve_in(&sample, &workspace, "shipping", Some("aarch64-apple-darwin"))?,
            EnvFormat::Kv,
            false,
        )?;
        assert!(
            mac.lines().any(|line| line == "MACOSX_DEPLOYMENT_TARGET=13.0"),
            "{mac}"
        );
        assert!(
            mac.lines().any(|line| line == "REGIA_BUILD_PROFILE=shipping"),
            "{mac}"
        );
        Ok(())
    }

    #[test]
    fn release_and_dev_profiles() -> Result<()> {
        let root = workspace_root()?;
        let sample = root.join("samples/sim_bridge");
        if !sample.join("Regia.toml").is_file() {
            eprintln!("skipped: this tree has no samples/sim_bridge (a source export)");
            return Ok(());
        }
        let release = resolve_in(&sample, &root, "release", Some(TRIPLES[0]))?;
        assert!(release.profile_config.is_empty());
        assert!(
            release
                .env
                .contains(&("REGIA_BUILD_PROFILE", "release".to_string()))
        );
        let dev = resolve_in(&sample, &root, "dev", Some("aarch64-apple-darwin"))?;
        assert_eq!(dev.env, [("MACOSX_DEPLOYMENT_TARGET", "13.0".to_string())]);
        assert!(dev.remap.is_none());
        let unknown = resolve_in(&sample, &root, "no-such-profile", None)
            .err()
            .map(|e| format!("{e:#}"));
        assert!(unknown.is_some_and(|e| e.starts_with("build_env_profile_unknown:")));
        Ok(())
    }
}
