// SPDX-License-Identifier: MPL-2.0
//! The GitHub workflows agree with the merge gate and the nightly registry (ADR-1379):
//!
//! - `ci.yml` runs every check `cargo xtask preflight` runs (the gate's cheap checks, in the
//!   gate's order), so a check added to the gate cannot be forgotten in CI;
//! - `ci.yml` does not skip a `docs/` file that a crate compiles in;
//! - every `cargo xtask` command in `nightly.yml` is a registered nightly job, and every job that
//!   names `nightly.yml` as its wrapper runs there, with the same command;
//! - the nightly fuzzes every cargo-fuzz target in the tree, runs the sanitizer subsets, builds every
//!   sanitizer recipe with `--cfg sanitizer_compat`, and sizes cargo's jobs to the runner's memory
//!   before its first build (ADR-11215).

use std::path::{Path, PathBuf};

use xtask::ci_registry::{NIGHTLY_PATH, parse_nightly};
use xtask::preflight::{Scope, StepKind, external_includes, members, plan};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// The `run:` commands of a workflow, one per line, `run: |` blocks included.
fn run_lines(workflow: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block_indent: Option<usize> = None;
    for line in workflow.lines() {
        let indent = line.len() - line.trim_start().len();
        if let Some(block) = block_indent {
            if !line.trim().is_empty() && indent > block {
                out.push(line.trim().to_string());
                continue;
            }
            block_indent = None;
        }
        let trimmed = line.trim_start().trim_start_matches("- ");
        if let Some(command) = trimmed.strip_prefix("run:") {
            let command = command.trim();
            if command == "|" {
                block_indent = Some(indent);
            } else {
                out.push(command.trim_matches('"').to_string());
            }
        }
    }
    out
}

/// The `paths-ignore` patterns of a workflow (`[a, b]` lists).
fn paths_ignore(workflow: &str) -> Vec<String> {
    workflow
        .lines()
        .filter_map(|l| l.trim().strip_prefix("paths-ignore:"))
        .flat_map(|list| {
            list.trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether a `paths-ignore` pattern (`dir/**` or an exact path) matches `path`.
fn ignored(pattern: &str, path: &str) -> bool {
    match pattern.strip_suffix("/**") {
        Some(dir) => path.starts_with(&format!("{dir}/")),
        None => pattern == path,
    }
}

#[test]
fn ci_runs_every_check_the_gate_runs() {
    let ci = read(".github/workflows/ci.yml");
    let runs = run_lines(&ci);
    let has = |needle: &str| runs.iter().any(|r| r.contains(needle));
    for step in plan(&Scope::Workspace, true, true, "main") {
        match &step.kind {
            StepKind::Xtask(args) => {
                let command = format!("cargo xtask {}", args.join(" "));
                assert!(
                    runs.iter().any(|r| r == &command),
                    "ci.yml does not run the gate step `{}` ({command})",
                    step.name
                );
            }
            StepKind::Cargo { args, .. } => {
                let sub = args.first().map(String::as_str).unwrap_or_default();
                let needle = match sub {
                    "fmt" => "cargo fmt --all",
                    "clippy" => "cargo clippy --workspace --all-targets",
                    "doc" => "cargo doc --workspace --no-deps",
                    "test" => "cargo test --workspace",
                    other => panic!("a new cargo gate step `{other}`: teach this test and ci.yml about it"),
                };
                assert!(
                    has(needle),
                    "ci.yml does not run `{needle}` (gate step `{}`)",
                    step.name
                );
            }
            StepKind::ConflictMarkers => {
                assert!(
                    has("git grep --untracked -l -E '^(<<<<<<<|>>>>>>>) '"),
                    "ci.yml does not refuse conflict markers like the gate"
                );
            }
        }
    }
    // Clippy denies warnings, as the gate does.
    assert!(has("-- -D warnings"), "ci.yml clippy does not deny warnings");
    assert!(
        ci.contains("RUSTDOCFLAGS: -D warnings"),
        "ci.yml rustdoc does not deny warnings"
    );
}

#[test]
fn ci_does_not_skip_docs_that_crates_compile_in() {
    let patterns = paths_ignore(&read(".github/workflows/ci.yml"));
    assert!(!patterns.is_empty(), "ci.yml has no paths-ignore at all");
    assert!(
        !patterns.iter().any(|p| p == "docs/**"),
        "ci.yml skips every docs/ change, but crates include docs/ files: {patterns:?}"
    );
    let root = root();
    let members = members(&root).expect("cargo metadata");
    let includes = external_includes(&root, &members);
    assert!(
        includes.iter().any(|(path, _)| path.starts_with("docs/")),
        "expected at least one docs/ include (docs/formats/*.ron); the include scan found none"
    );
    for (path, member) in &includes {
        for pattern in &patterns {
            assert!(
                !ignored(pattern, path),
                "ci.yml paths-ignore `{pattern}` skips {path}, which {member} compiles in"
            );
        }
    }
}

#[test]
fn nightly_workflow_and_registry_agree() {
    let workflow = read(".github/workflows/nightly.yml");
    let commands: Vec<String> = run_lines(&workflow)
        .into_iter()
        .filter(|r| r.starts_with("cargo xtask ") || r.starts_with("cargo ndk "))
        .collect();
    assert!(!commands.is_empty(), "nightly.yml runs no cargo xtask command");
    let registry = parse_nightly(&read(NIGHTLY_PATH)).expect("the nightly registry parses");
    for command in &commands {
        assert!(
            registry.jobs.iter().any(|j| &j.command == command),
            "nightly.yml runs `{command}`, which no job in {NIGHTLY_PATH} registers"
        );
    }
    // A job the workflow wraps may be a script (`bash scripts/tsan-subset.sh`): look for it among every
    // `run:` line, not only the cargo ones.
    let all_runs = run_lines(&workflow);
    for job in registry
        .jobs
        .iter()
        .filter(|j| j.wrapper.as_deref() == Some(".github/workflows/nightly.yml"))
    {
        assert!(
            all_runs.contains(&job.command),
            "job `{}` names nightly.yml as its wrapper, but nightly.yml does not run `{}`",
            job.id,
            job.command
        );
        assert_eq!(
            job.status.label(),
            "scheduled",
            "job `{}` runs from a CI schedule",
            job.id
        );
    }
}

#[test]
fn the_workflow_parsers_read_block_and_inline_runs() {
    let yaml = "steps:\n  - run: cargo xtask a\n  - name: b\n    run: |\n      export X=1\n      cargo xtask b --flag\n  - run: \"! git grep x\"\n";
    assert_eq!(
        run_lines(yaml),
        [
            "cargo xtask a",
            "export X=1",
            "cargo xtask b --flag",
            "! git grep x"
        ]
    );
    let on = "on:\n  push:\n    paths-ignore: [docs/evidence/**, README.md]\n";
    assert_eq!(paths_ignore(on), ["docs/evidence/**", "README.md"]);
    assert!(ignored("docs/evidence/**", "docs/evidence/a.png"));
    assert!(!ignored("docs/evidence/**", "docs/formats/a.ron"));
    assert!(ignored("README.md", "README.md"));
}

/// The repository variables a workflow's text reads outside comment lines: `(line number, name)` for each
/// `vars.NAME` and `vars['NAME']`. The names are upper-cased, because GitHub matches them without regard to case.
fn repo_var_reads(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let line = line.to_ascii_uppercase();
        for read in ["VARS.", "VARS['"] {
            for (at, _) in line.match_indices(read) {
                let name = line[at + read.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                out.push((n + 1, name));
            }
        }
    }
    out
}

/// The workflows read the project's repository variables by their `REGIA_` names only: no line outside a comment
/// reads a `vars.FERRITE_*` fallback (docs/rename-regia.md), and the nightly GPU job still reads the two
/// `vars.REGIA_*` variables that switch it on and locate its content.
#[test]
fn workflow_variables_read_only_the_regia_names() {
    let sample = "# vars.FERRITE_A\nif: vars.REGIA_B || vars.FERRITE_B\nx: ${{ vars['ferrite_C'] }}\n";
    assert_eq!(
        repo_var_reads(sample),
        [
            (2, "REGIA_B".to_string()),
            (2, "FERRITE_B".to_string()),
            (3, "FERRITE_C".to_string())
        ]
    );

    let dir = root().join(".github/workflows");
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
    let mut workflows = 0;
    let mut legacy = Vec::new();
    for entry in entries {
        let path = entry
            .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
            .path();
        if !matches!(path.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")) {
            continue;
        }
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        workflows += 1;
        for (line, name) in repo_var_reads(&text) {
            if name.starts_with("FERRITE_") {
                legacy.push(format!("{}:{line}: vars.{name}", path.display()));
            }
        }
    }
    assert!(workflows > 0, "no workflow was found in {}", dir.display());
    assert!(
        legacy.is_empty(),
        "the workflows read only vars.REGIA_*; these lines read a pre-rename variable:\n{}",
        legacy.join("\n")
    );

    // The public export drops the self-hosted GPU job, the only reader, together with the export manifest
    // (ADR-11157); a tree that has the manifest must still have the job's two reads.
    let nightly = jobs(&read(".github/workflows/nightly.yml"));
    let names: std::collections::BTreeSet<String> = nightly
        .iter()
        .filter(|(id, _)| id == "player-sweep")
        .flat_map(|(_, text)| repo_var_reads(text))
        .map(|(_, name)| name)
        .filter(|name| name.starts_with("REGIA_"))
        .collect();
    let public_export = !root().join("xtask/public-export.toml").exists();
    assert!(
        names.len() >= 2 || (public_export && names.is_empty()),
        "the nightly GPU job reads two vars.REGIA_* variables; found {names:?}"
    );
}

/// The jobs of a workflow: `(job id, the job's text)`, from the two-space keys under `jobs:`.
fn jobs(workflow: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut in_jobs = false;
    for line in workflow.lines() {
        if line == "jobs:" {
            in_jobs = true;
            continue;
        }
        if !in_jobs {
            continue;
        }
        if !line.is_empty() && !line.starts_with(' ') {
            break;
        }
        let key = line
            .strip_prefix("  ")
            .filter(|rest| !rest.starts_with(' ') && !rest.starts_with('#'));
        if let Some(id) = key.and_then(|k| k.trim_end().strip_suffix(':')) {
            out.push((id.to_string(), String::new()));
        } else if let Some((_, text)) = out.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    out
}

/// The steps of a job's text, each with its `env:` and `run:` lines (split at `- ` items six spaces in).
fn steps(job: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in job.lines() {
        if line.starts_with("      - ") {
            out.push(String::new());
        }
        if let Some(step) = out.last_mut() {
            step.push_str(line);
            step.push('\n');
        }
    }
    out
}

fn job<'a>(all: &'a [(String, String)], id: &str) -> &'a str {
    all.iter()
        .find(|(name, _)| name == id)
        .map(|(_, text)| text.as_str())
        .unwrap_or_else(|| panic!("nightly.yml has no job `{id}`"))
}

/// The `[[bin]]` names of every cargo-fuzz crate (`[package.metadata] cargo-fuzz = true`) in the tree.
fn cargo_fuzz_bins() -> Vec<(String, String)> {
    let mut manifests = vec![PathBuf::from("fuzz/Cargo.toml")];
    let crates = root().join("crates");
    let mut names: Vec<_> = std::fs::read_dir(&crates)
        .expect("crates/ is readable")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let rel = PathBuf::from("crates").join(name).join("fuzz/Cargo.toml");
        if root().join(&rel).is_file() {
            manifests.push(rel);
        }
    }
    let mut out = Vec::new();
    for rel in manifests {
        let rel = rel.to_string_lossy().replace('\\', "/");
        let manifest: toml::Value = toml::from_str(&read(&rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let is_fuzz = manifest
            .get("package")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("cargo-fuzz"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        if !is_fuzz {
            continue;
        }
        let bins = manifest
            .get("bin")
            .and_then(toml::Value::as_array)
            .cloned()
            .unwrap_or_default();
        for bin in bins {
            if let Some(name) = bin.get("name").and_then(toml::Value::as_str) {
                out.push((rel.clone(), name.to_string()));
            }
        }
    }
    out
}

/// ADR-11215: every cargo-fuzz target in the tree is fuzzed by the nightly. The registry binary (`fuzz/`) runs through
/// `cargo xtask fuzz run-all`; a crate's own cargo-fuzz targets run through `cargo +nightly fuzz run <bin>` from that
/// crate's `fuzz/` directory. `regia_media`'s `opus_packet` had seeds and a book row but no nightly run until then.
#[test]
fn the_nightly_fuzzes_every_cargo_fuzz_target() {
    let workflow = read(".github/workflows/nightly.yml");
    let all = jobs(&workflow);
    let fuzz = job(&all, "fuzz");
    let runs = run_lines(fuzz);
    let bins = cargo_fuzz_bins();
    assert!(
        bins.iter()
            .any(|(m, b)| m == "fuzz/Cargo.toml" && b == "registry"),
        "the registry fuzz binary was not found: {bins:?}"
    );
    assert!(
        bins.iter().any(|(m, _)| m.starts_with("crates/")),
        "no crate-level cargo-fuzz target was found: {bins:?}"
    );
    for (manifest, bin) in &bins {
        if manifest == "fuzz/Cargo.toml" {
            assert!(
                runs.iter().any(|r| r.starts_with("cargo xtask fuzz run-all")),
                "the nightly fuzz job does not run `cargo xtask fuzz run-all` (the `{bin}` binary of {manifest})"
            );
            continue;
        }
        let dir = manifest.trim_end_matches("/Cargo.toml");
        let ran = steps(fuzz).iter().any(|step| {
            let lines = run_lines(step);
            lines.iter().any(|l| l == &format!("cd {dir}"))
                && lines
                    .iter()
                    .any(|l| l.starts_with(&format!("cargo +nightly fuzz run {bin} ")))
        });
        assert!(
            ran,
            "the nightly fuzz job never runs the cargo-fuzz target `{bin}` of {manifest} (`cd {dir}` then `cargo +nightly fuzz run {bin} ...`)"
        );
    }
}

/// ADR-11215: the ThreadSanitizer and AddressSanitizer subsets of docs/06 section 14 run every night, as registered jobs.
#[test]
fn the_nightly_runs_the_sanitizer_subsets() {
    let workflow = read(".github/workflows/nightly.yml");
    let runs = run_lines(&workflow);
    let registry = parse_nightly(&read(NIGHTLY_PATH)).expect("the nightly registry parses");
    for (id, command) in [
        ("tsan-subset", "bash scripts/tsan-subset.sh"),
        ("asan-subset", "bash scripts/asan-subset.sh"),
    ] {
        assert!(
            runs.iter().any(|r| r == command),
            "nightly.yml does not run `{command}`"
        );
        let job = registry
            .jobs
            .iter()
            .find(|j| j.id == id)
            .unwrap_or_else(|| panic!("{NIGHTLY_PATH} has no job `{id}`"));
        assert_eq!(job.command, command, "job `{id}`");
        assert_eq!(
            job.wrapper.as_deref(),
            Some(".github/workflows/nightly.yml"),
            "job `{id}` must name nightly.yml as its wrapper"
        );
        assert_eq!(job.status.label(), "scheduled", "job `{id}`");
        let script = command.trim_start_matches("bash ");
        assert!(root().join(script).is_file(), "{script} is missing");
    }
}

/// docs/06 section 14: `--cfg sanitizer_compat` is not optional in any sanitizer recipe of this workspace (without it
/// `crash-handler`'s `pthread_create` hides threads: TSan faults, ASan aborts at a join). Every script that sets
/// `-Zsanitizer=` sets it, and every nightly step that builds under a sanitizer (cargo-fuzz, `-Zsanitizer`) sets it.
#[test]
fn every_sanitizer_recipe_sets_sanitizer_compat() {
    let scripts = root().join("scripts");
    let mut names: Vec<_> = std::fs::read_dir(&scripts)
        .expect("scripts/ is readable")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".sh"))
        .collect();
    names.sort();
    let mut sanitized = 0;
    for name in names {
        let text = read(&format!("scripts/{name}"));
        for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
            if line.contains("-Zsanitizer=") {
                sanitized += 1;
                assert!(
                    line.contains("--cfg sanitizer_compat"),
                    "scripts/{name} sets -Zsanitizer without --cfg sanitizer_compat: {line}"
                );
            }
        }
    }
    assert!(
        sanitized >= 2,
        "expected the TSan and ASan scripts; found {sanitized} sanitizer lines"
    );
    let workflow = read(".github/workflows/nightly.yml");
    for (id, text) in jobs(&workflow) {
        for step in steps(&text) {
            let builds_sanitized = run_lines(&step)
                .iter()
                .any(|l| l.contains("-Zsanitizer") || l.starts_with("cargo +nightly fuzz "));
            if builds_sanitized {
                assert!(
                    step.contains("--cfg sanitizer_compat"),
                    "nightly.yml job `{id}` builds under a sanitizer without --cfg sanitizer_compat:\n{step}"
                );
            }
        }
    }
}

/// ADR-11215: the nightly jobs that build the most (fuzz, sanitizers) size cargo's jobs to the runner's memory before
/// their first cargo command. From 11-21 to 11-27 every dev-runner fuzz night ended with rustc killed by SIGKILL.
#[test]
fn heavy_nightly_jobs_size_cargo_jobs_before_building() {
    let workflow = read(".github/workflows/nightly.yml");
    let all = jobs(&workflow);
    for id in ["fuzz", "sanitizers"] {
        let runs = run_lines(job(&all, id));
        let sized = runs
            .iter()
            .position(|r| r.starts_with("bash scripts/ci-build-jobs.sh >> "))
            .unwrap_or_else(|| panic!("nightly.yml job `{id}` does not run scripts/ci-build-jobs.sh"));
        let first_build = runs
            .iter()
            .position(|r| {
                r.starts_with("cargo ") || (r.starts_with("bash scripts/") && !r.contains("ci-build-jobs"))
            })
            .unwrap_or_else(|| panic!("nightly.yml job `{id}` builds nothing"));
        assert!(
            sized < first_build,
            "nightly.yml job `{id}` sizes its cargo jobs after its first build (`{}`)",
            runs[first_build]
        );
    }
}

/// `scripts/ci-build-jobs.sh` takes the smaller of MemAvailable and the cgroup's free room, three GiB per job, between
/// one job and the core count; a job count already set is kept.
#[cfg(unix)]
#[test]
fn ci_build_jobs_follows_the_tighter_memory_limit() {
    let dir = regia_test_utils::unique_temp_dir("ci-build-jobs");
    let gib: u64 = 1024 * 1024 * 1024;
    let write = |rel: &str, text: String| {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture dir");
        }
        std::fs::write(path, text).expect("fixture file");
    };
    write(
        "meminfo",
        format!("MemTotal: 16000000 kB\nMemAvailable: {} kB\n", 15 * gib / 1024),
    );
    write("zero-meminfo", "MemAvailable: 0 kB\n".into());
    write("missing-available-meminfo", "MemTotal: 16000000 kB\n".into());
    write("v2/memory.max", format!("{}\n", 8 * gib));
    write("v2/memory.current", format!("{}\n", gib));
    write("v1/memory/memory.limit_in_bytes", "9223372036854771712\n".into());
    write("v1/memory/memory.usage_in_bytes", format!("{}\n", gib));
    write("unlimited/memory.max", "max\n".into());
    write("tiny/memory.max", format!("{}\n", gib));
    let run = |meminfo: &str, cgroup: &str, cores: &str, preset: Option<&str>| -> String {
        let mut cmd = std::process::Command::new("bash");
        cmd.arg(root().join("scripts/ci-build-jobs.sh"))
            .env("REGIA_MEMINFO", dir.join(meminfo))
            .env("REGIA_CGROUP_DIR", dir.join(cgroup))
            .env("REGIA_NPROC", cores)
            .env_remove("REGIA_GB_PER_JOB")
            .env_remove("CARGO_BUILD_JOBS");
        if let Some(jobs) = preset {
            cmd.env("CARGO_BUILD_JOBS", jobs);
        }
        let out = cmd.output().expect("bash runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // cgroup v2: 8 GiB limit, 1 GiB used: 7 GiB / 3 = 2 jobs, under MemAvailable's 15 GiB.
    assert_eq!(run("meminfo", "v2", "4", None), "CARGO_BUILD_JOBS=2");
    // cgroup v1's "no limit" number: MemAvailable 15 GiB / 3 = 5, capped at 4 cores.
    assert_eq!(run("meminfo", "v1", "4", None), "CARGO_BUILD_JOBS=4");
    assert_eq!(run("meminfo", "unlimited", "16", None), "CARGO_BUILD_JOBS=5");
    // Less than one job's worth still builds, with one job.
    assert_eq!(run("meminfo", "tiny", "4", None), "CARGO_BUILD_JOBS=1");
    assert_eq!(run("meminfo", "v2", "4", Some("7")), "CARGO_BUILD_JOBS=7");
    // A measured zero is tighter than the cgroup's room; an absent measurement falls back to that room.
    assert_eq!(run("zero-meminfo", "v2", "4", None), "CARGO_BUILD_JOBS=1");
    assert_eq!(
        run("missing-available-meminfo", "v2", "4", None),
        "CARGO_BUILD_JOBS=2"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_job_and_step_splitters_read_a_workflow() {
    let yaml = "name: n\njobs:\n  a:\n    # c\n    steps:\n      - run: one\n      - name: two\n        env:\n          X: 1\n        run: |\n          cd d\n          cargo x\n  b:\n    steps:\n      - run: three\n";
    let all = jobs(yaml);
    assert_eq!(
        all.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    let a = steps(&all[0].1);
    assert_eq!(a.len(), 2);
    assert_eq!(run_lines(&a[0]), ["one"]);
    assert!(a[1].contains("X: 1"));
    assert_eq!(run_lines(&a[1]), ["cd d", "cargo x"]);
    assert_eq!(run_lines(&all[1].1), ["three"]);
}
