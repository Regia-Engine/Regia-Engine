// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask test-shard --shard I --of N`: one shard of the workspace tests, for a GitHub-hosted
//! runner (ADR-11227).
//!
//! `cargo test --workspace` links every test binary of the workspace before it runs one: hundreds of
//! statically linked debug executables, far more than a hosted runner's disk holds, and v0.7.2's
//! public `build-times` job (the same all-targets build) died with the disk full. A shard runs
//! `cargo test -p <package>` for its share of the workspace members, one package at a time, and deletes
//! that package's test and example executables before the next one, so the disk holds the libraries
//! and one package's tests at most. The packages are split by weight (one per lib/bin target, one per
//! test target), heaviest first onto the lightest shard, so every shard gets a similar share; the split
//! depends only on the workspace's packages and targets, never on the host.
//!
//! The self-hosted runners keep `cargo test --workspace` (ci.yml), which unifies features across the
//! workspace; a shard builds each package with its own features, as `cargo test -p` does.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use serde_json::Value;

/// Arguments of `cargo xtask test-shard`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// This shard's index, from 0.
    #[arg(long)]
    pub shard: usize,
    /// The number of shards.
    #[arg(long)]
    pub of: usize,
    /// Print this shard's packages and exit.
    #[arg(long)]
    pub dry_run: bool,
    /// Keep each package's test executables (for a local look; the hosted runner needs them deleted).
    #[arg(long)]
    pub keep: bool,
}

/// One workspace member as the split sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// Package name (`cargo test -p NAME`).
    pub name: String,
    /// Target names (lib, bins, tests, benches, examples) as their executables' file names spell
    /// them: with `-` as `_` (`deps/`) and as written (the links under `examples/`).
    pub targets: Vec<String>,
    /// Weight for the split: one per lib or bin target, one per test target.
    pub weight: usize,
}

/// The workspace members of `cargo metadata --format-version 1 --no-deps` output.
pub fn members(metadata: &Value) -> Result<Vec<Member>> {
    let ids: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .context("cargo metadata has no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut out = Vec::new();
    for package in metadata["packages"]
        .as_array()
        .context("cargo metadata has no packages")?
    {
        let Some(id) = package["id"].as_str() else {
            continue;
        };
        if !ids.contains(id) {
            continue;
        }
        let name = package["name"]
            .as_str()
            .context("a package without a name")?
            .to_string();
        let mut targets = Vec::new();
        let mut weight = 0;
        for target in package["targets"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let kinds: Vec<&str> = target["kind"]
                .as_array()
                .map(|k| k.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if kinds.contains(&"custom-build") {
                continue;
            }
            if let Some(t) = target["name"].as_str() {
                // `deps/` names use `_`; the example links under `examples/` keep the target's own name.
                targets.push(t.replace('-', "_"));
                targets.push(t.to_string());
            }
            if kinds.iter().any(|k| {
                matches!(
                    *k,
                    "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro" | "bin" | "test"
                )
            }) {
                weight += 1;
            }
        }
        targets.sort();
        targets.dedup();
        out.push(Member {
            name,
            targets,
            weight: weight.max(1),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The members of shard `shard` of `of`: heaviest first (then by name), each onto the shard with the
/// least weight so far (the lowest index on a tie). Every member lands in exactly one shard.
pub fn split(members: &[Member], shard: usize, of: usize) -> Vec<Member> {
    let mut order: Vec<&Member> = members.iter().collect();
    order.sort_by(|a, b| b.weight.cmp(&a.weight).then_with(|| a.name.cmp(&b.name)));
    let mut load = vec![0usize; of.max(1)];
    let mut mine = Vec::new();
    for m in order {
        let lightest = (0..load.len()).min_by_key(|&i| (load[i], i)).unwrap_or(0);
        load[lightest] += m.weight;
        if lightest == shard {
            mine.push(m.clone());
        }
    }
    mine.sort_by(|a, b| a.name.cmp(&b.name));
    mine
}

/// Whether `file` is an executable cargo wrote for one of `targets`: `<target>-<16 hex>` (a test
/// executable under `deps/`, no extension) or `<target>` / `<target>-<16 hex>` under `examples/`.
pub fn is_target_executable(file: &str, targets: &[String]) -> bool {
    let stem = match file.rsplit_once('-') {
        Some((stem, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => stem,
        _ => file,
    };
    !file.contains('.') && targets.iter().any(|t| t == stem)
}

/// The executables of `member` under `profile_dir` (`target/debug`): its test executables in `deps/`
/// and its examples in `examples/`. Libraries, `.d` files and build scripts stay.
pub fn executables(profile_dir: &Path, member: &Member) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for sub in ["deps", "examples"] {
        let Ok(entries) = std::fs::read_dir(profile_dir.join(sub)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_file = entry.file_type().is_ok_and(|t| t.is_file());
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_file && is_target_executable(&name, &member.targets) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|p| if p.is_absolute() { p } else { root.join(p) })
        .unwrap_or_else(|| root.join("target"))
}

/// Runs `cargo xtask test-shard`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.of == 0 || args.shard >= args.of {
        bail!("--shard must be below --of (got {} of {})", args.shard, args.of);
    }
    let output = Command::new(cargo())
        .current_dir(root)
        .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let metadata: Value = serde_json::from_slice(&output.stdout).context("parsing cargo metadata")?;
    let all = members(&metadata)?;
    let mine = split(&all, args.shard, args.of);
    println!(
        "test-shard {} of {}: {} of {} packages: {}",
        args.shard,
        args.of,
        mine.len(),
        all.len(),
        mine.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(" ")
    );
    if args.dry_run {
        return Ok(ExitCode::SUCCESS);
    }
    let profile_dir = target_dir(root).join("debug");
    let mut failed = Vec::new();
    for member in &mine {
        println!("test-shard: cargo test -p {} --locked", member.name);
        let status = Command::new(cargo())
            .current_dir(root)
            .args(["test", "-p", &member.name, "--locked"])
            .status()
            .with_context(|| format!("running cargo test -p {}", member.name))?;
        if !status.success() {
            failed.push(member.name.clone());
        }
        if !args.keep {
            for exe in executables(&profile_dir, member) {
                std::fs::remove_file(&exe).with_context(|| format!("removing {}", exe.display()))?;
            }
        }
    }
    if failed.is_empty() {
        println!("test-shard {} of {}: every package passed", args.shard, args.of);
        return Ok(ExitCode::SUCCESS);
    }
    eprintln!(
        "test-shard {} of {}: failed: {}",
        args.shard,
        args.of,
        failed.join(" ")
    );
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn member(name: &str, weight: usize) -> Member {
        Member {
            name: name.into(),
            targets: vec![name.into()],
            weight,
        }
    }

    /// Workspace members only, custom-build targets left out, `-` in target names as `_`, weight
    /// one per lib/bin/test target (examples and benches add none).
    #[test]
    fn members_reads_workspace_packages_and_their_targets() {
        let metadata = json!({
            "workspace_members": ["a 0.1.0 (path+file:///w/a)", "b-cli 0.1.0 (path+file:///w/b)"],
            "packages": [
                {"id": "a 0.1.0 (path+file:///w/a)", "name": "a", "targets": [
                    {"name": "a", "kind": ["lib"]},
                    {"name": "build-script-build", "kind": ["custom-build"]},
                    {"name": "round-trip", "kind": ["test"]},
                    {"name": "demo", "kind": ["example"]},
                    {"name": "speed", "kind": ["bench"]}
                ]},
                {"id": "b-cli 0.1.0 (path+file:///w/b)", "name": "b-cli", "targets": [
                    {"name": "b-cli", "kind": ["bin"]}
                ]},
                {"id": "serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)", "name": "serde", "targets": [
                    {"name": "serde", "kind": ["lib"]}
                ]}
            ]
        });
        let got = members(&metadata).expect("test fixture");
        assert_eq!(
            got,
            vec![
                Member {
                    name: "a".into(),
                    targets: vec![
                        "a".into(),
                        "demo".into(),
                        "round-trip".into(),
                        "round_trip".into(),
                        "speed".into()
                    ],
                    weight: 2,
                },
                Member {
                    name: "b-cli".into(),
                    targets: vec!["b-cli".into(), "b_cli".into()],
                    weight: 1,
                },
            ]
        );
    }

    /// Every member lands in exactly one shard, the shards' weights differ by at most the heaviest
    /// member, and the split does not depend on the input order.
    #[test]
    fn split_covers_every_member_once_and_balances_weight() {
        let all: Vec<Member> = (0..23)
            .map(|i| member(&format!("crate_{i:02}"), 1 + (i * 7) % 5))
            .collect();
        let of = 4;
        let shards: Vec<Vec<Member>> = (0..of).map(|s| split(&all, s, of)).collect();
        let mut seen: Vec<String> = shards.iter().flatten().map(|m| m.name.clone()).collect();
        seen.sort();
        let mut names: Vec<String> = all.iter().map(|m| m.name.clone()).collect();
        names.sort();
        assert_eq!(seen, names);
        let weights: Vec<usize> = shards.iter().map(|s| s.iter().map(|m| m.weight).sum()).collect();
        let heaviest = all.iter().map(|m| m.weight).max().unwrap_or(0);
        let (lo, hi) = (
            weights.iter().min().copied().unwrap_or(0),
            weights.iter().max().copied().unwrap_or(0),
        );
        assert!(hi - lo <= heaviest, "{weights:?}");
        let mut reversed = all.clone();
        reversed.reverse();
        for (s, shard) in shards.iter().enumerate() {
            assert_eq!(&split(&reversed, s, of), shard, "shard {s}");
        }
        assert_eq!(split(&all, 0, 1).len(), all.len());
    }

    /// Test executables (`<target>-<16 hex>`, no extension) and examples match; libraries, rlibs,
    /// `.d` files, other targets and a name that only starts like the target do not.
    #[test]
    fn only_the_members_executables_match() {
        let targets = vec!["regia_core".to_string(), "round_trip".to_string()];
        for yes in [
            "regia_core-0123456789abcdef",
            "round_trip-fedcba9876543210",
            "round_trip",
        ] {
            assert!(is_target_executable(yes, &targets), "{yes}");
        }
        for no in [
            "libregia_core-0123456789abcdef.rlib",
            "libregia_core-0123456789abcdef.rmeta",
            "regia_core-0123456789abcdef.d",
            "regia_core_extra-0123456789abcdef",
            "regia-0123456789abcdef",
            "regia_core-0123456789abcde",
            "libregia_core.so",
        ] {
            assert!(!is_target_executable(no, &targets), "{no}");
        }
    }

    /// `executables` lists the member's files under `deps/` and `examples/` and nothing else.
    #[test]
    fn executables_lists_deps_and_examples_of_the_member() {
        let dir = regia_test_utils::unique_temp_dir("test-shard-exes");
        for rel in [
            "deps/a-0123456789abcdef",
            "deps/liba-0123456789abcdef.rlib",
            "deps/b-0123456789abcdef",
            "examples/demo",
            "build/a-1111111111111111/build-script-build",
        ] {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            std::fs::write(&p, b"x").expect("test fixture");
        }
        let a = Member {
            name: "a".into(),
            targets: vec!["a".into(), "demo".into()],
            weight: 1,
        };
        assert_eq!(
            executables(&dir, &a),
            vec![dir.join("deps/a-0123456789abcdef"), dir.join("examples/demo")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
