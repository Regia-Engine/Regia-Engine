// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask phys-conformance`: the physics backend conformance list.
//!
//! `crates/regia_physics/tests/conformance.toml` holds one row per regia_physics test file, per
//! physics test in a dependent crate and per sample that uses physics, each tagged `alpha`, `later`,
//! `rapier-only` or `2d` with the capabilities it needs. `--check` validates the list: known tags and
//! capabilities, `alpha` rows needing only alpha capabilities, every regia_physics test file listed
//! once, and every non-pending path present. The default mode runs `cargo test -p <package> <run>` for
//! each row of one tag and prints `N of M <tag> files green (backend <name>)`.
//!
//! A row is green only when its `cargo test` succeeds *and* runs at least one test: libtest exits 0
//! when a filter matches nothing or a `#![cfg(feature = ..)]` file compiles to an empty binary, so
//! the exit status alone would count a row that tested nothing.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Path of the list, relative to the repository root.
pub const LIST_PATH: &str = "crates/regia_physics/tests/conformance.toml";

/// Row tags.
pub const TAGS: &[&str] = &["alpha", "later", "rapier-only", "2d"];

/// Row kinds.
pub const KINDS: &[&str] = &["physics", "dependent", "sample"];

/// The capability vocabulary of the `needs` field.
pub const NEEDS: &[&str] = &[
    "bodies",
    "shapes-convex",
    "mesh",
    "heightfield",
    "compound",
    "queries",
    "events",
    "sensors",
    "ccd",
    "sleeping",
    "joints-core",
    "joints-d6",
    "ragdoll",
    "character",
    "vehicle",
    "snapshot",
    "debug-draw",
];

/// Capabilities a second backend provides first; an `alpha` row needs nothing else.
pub const ALPHA_NEEDS: &[&str] = &[
    "bodies",
    "shapes-convex",
    "mesh",
    "heightfield",
    "queries",
    "events",
    "sensors",
    "ccd",
    "sleeping",
    "joints-core",
    "snapshot",
];

/// Command-line options of `cargo xtask phys-conformance`.
#[derive(clap::Args, Clone, Debug)]
pub struct Args {
    /// Validate the list and exit; runs no tests.
    #[arg(long)]
    pub check: bool,
    /// Print the rows of `--tag` and the per-tag counts; runs no tests.
    #[arg(long)]
    pub list: bool,
    /// Tag whose rows run.
    #[arg(long, default_value = "alpha")]
    pub tag: String,
    /// Backend name printed in the summary line.
    #[arg(long, default_value = "phys_v2")]
    pub backend: String,
    /// Extra `--features` passed to each `cargo test`, for a backend behind a feature.
    #[arg(long)]
    pub features: Option<String>,
}

/// One row of the list.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    /// File or package directory, relative to the repository root.
    pub path: String,
    /// `physics`, `dependent` or `sample`.
    pub kind: String,
    /// Cargo package that owns the row.
    pub package: String,
    /// Arguments after `cargo test -p <package>`; `None` runs the package's whole test run.
    #[serde(default)]
    pub run: Option<String>,
    /// `alpha`, `later`, `rapier-only` or `2d`.
    pub tag: String,
    /// Capabilities the row exercises.
    pub needs: Vec<String>,
    /// Work item that makes the row pass on a second backend.
    pub owner_lane: String,
    /// The file is not on this branch yet.
    #[serde(default)]
    pub pending: bool,
    /// Free text.
    #[serde(default)]
    pub notes: Option<String>,
    /// Cargo features the row's tests are compiled with (a file behind `#![cfg(feature = ..)]`
    /// has no tests without them).
    #[serde(default)]
    pub features: Vec<String>,
}

/// The parsed list.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    /// Rows in file order.
    pub row: Vec<Row>,
}

/// Parses the list text.
pub fn parse(text: &str) -> Result<List> {
    toml::from_str(text).context("parsing the conformance list")
}

/// Every regia_physics integration-test source the list must name: `tests/*.rs` and the
/// `tests/suite/*.rs` modules other than `main.rs`, as repository-relative paths.
pub fn physics_test_files(root: &Path) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for (dir, skip) in [
        ("crates/regia_physics/tests", None),
        ("crates/regia_physics/tests/suite", Some("main.rs")),
    ] {
        let abs = root.join(dir);
        let entries = fs::read_dir(&abs).with_context(|| format!("reading {}", abs.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || Some(name.as_str()) == skip {
                continue;
            }
            if entry.file_type()?.is_file() {
                out.insert(format!("{dir}/{name}"));
            }
        }
    }
    Ok(out)
}

/// Validates the list against the vocabulary and, given `files`, against the test sources on disk.
/// Returns one message per problem; empty means the list is valid.
pub fn validate(list: &List, root: Option<&Path>, files: Option<&BTreeSet<String>>) -> Vec<String> {
    let mut errs = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, r) in list.row.iter().enumerate() {
        let at = format!("row {} ({})", i + 1, r.path);
        if !TAGS.contains(&r.tag.as_str()) {
            errs.push(format!("{at}: unknown tag `{}`", r.tag));
        }
        if !KINDS.contains(&r.kind.as_str()) {
            errs.push(format!("{at}: unknown kind `{}`", r.kind));
        }
        if r.needs.is_empty() {
            errs.push(format!("{at}: empty needs"));
        }
        for n in &r.needs {
            if !NEEDS.contains(&n.as_str()) {
                errs.push(format!("{at}: unknown capability `{n}`"));
            } else if r.tag == "alpha" && !ALPHA_NEEDS.contains(&n.as_str()) {
                errs.push(format!("{at}: tagged alpha but needs `{n}`"));
            }
        }
        if r.owner_lane.trim().is_empty() {
            errs.push(format!("{at}: empty owner_lane"));
        }
        let key = (r.path.clone(), r.run.clone());
        if !seen.insert(key) {
            errs.push(format!("{at}: duplicate row"));
        }
        if let Some(root) = root
            && !r.pending
            && !root.join(&r.path).exists()
        {
            errs.push(format!("{at}: path does not exist"));
        }
    }
    if let Some(files) = files {
        let listed: BTreeSet<&str> = list.row.iter().map(|r| r.path.as_str()).collect();
        for f in files {
            if !listed.contains(f.as_str()) {
                errs.push(format!("{f}: regia_physics test file missing from the list"));
            }
        }
    }
    errs
}

/// Per-tag row counts, in `TAGS` order.
pub fn tag_counts(list: &List) -> Vec<(&'static str, usize)> {
    TAGS.iter()
        .map(|t| (*t, list.row.iter().filter(|r| r.tag == *t).count()))
        .collect()
}

/// The `cargo test` arguments of `row`, after the cargo binary: the package, the row's features
/// joined with the run's extra `features`, then the row's `run` arguments.
pub fn row_args(row: &Row, features: Option<&str>) -> Vec<String> {
    let mut args = vec!["test".to_string(), "-p".to_string(), row.package.clone()];
    let mut all: Vec<&str> = row.features.iter().map(String::as_str).collect();
    if let Some(f) = features {
        all.extend(f.split([',', ' ']).filter(|s| !s.is_empty()));
    }
    if !all.is_empty() {
        args.push("--features".to_string());
        args.push(all.join(","));
    }
    if let Some(run) = &row.run {
        args.extend(run.split_whitespace().map(str::to_string));
    }
    args
}

/// The number of tests one line of libtest output reports as run (passed + failed), or `None`
/// when it is not a `test result:` line. Ignored and filtered-out tests did not run.
pub fn tests_ran_in_line(line: &str) -> Option<usize> {
    let rest = line.trim().strip_prefix("test result: ")?;
    let mut ran = 0usize;
    for part in rest.split(';') {
        let mut words = part.split_whitespace().rev();
        let (Some(label), Some(count)) = (words.next(), words.next()) else {
            continue;
        };
        if label == "passed" || label == "failed" {
            ran += count.parse::<usize>().ok()?;
        }
    }
    Some(ran)
}

/// Whether a row is green: its `cargo test` succeeded and ran at least one test.
pub fn row_green(success: bool, tests_ran: usize) -> bool {
    success && tests_ran > 0
}

/// The summary line of a run.
pub fn summary_line(green: usize, total: usize, tag: &str, backend: &str) -> String {
    format!("{green} of {total} {tag} files green (backend {backend})")
}

/// Runs `cargo xtask phys-conformance`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let path = root.join(LIST_PATH);
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let list = parse(&text)?;
    let files = physics_test_files(root)?;
    let errs = validate(&list, Some(root), Some(&files));
    if !errs.is_empty() {
        for e in &errs {
            eprintln!("phys-conformance: {e}");
        }
        bail!("{} problem(s) in {LIST_PATH}", errs.len());
    }
    if !TAGS.contains(&args.tag.as_str()) {
        bail!("unknown tag `{}`; expected one of {TAGS:?}", args.tag);
    }
    let mut counts = String::new();
    for (t, n) in tag_counts(&list) {
        let _ = write!(counts, " {t}={n}");
    }
    if args.check {
        println!("phys-conformance: {} rows valid;{counts}", list.row.len());
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<&Row> = list
        .row
        .iter()
        .filter(|r| r.tag == args.tag && !r.pending)
        .collect();
    if args.list {
        for r in &rows {
            println!(
                "{:<9} {:<26} {}",
                r.kind,
                r.package,
                r.run.as_deref().unwrap_or("(all tests)")
            );
        }
        println!("{} {} rows;{counts}", rows.len(), args.tag);
        return Ok(ExitCode::SUCCESS);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut green = 0usize;
    let mut red = Vec::new();
    for r in &rows {
        let mut cmd = Command::new(&cargo);
        cmd.current_dir(root)
            .args(row_args(r, args.features.as_deref()))
            .stdout(Stdio::piped());
        eprintln!(
            "phys-conformance: {} ({})",
            r.path,
            r.run.as_deref().unwrap_or("all")
        );
        let mut child = cmd
            .spawn()
            .with_context(|| format!("running cargo test for {}", r.path))?;
        // Echo the test output and sum the tests every `test result:` line reports as run.
        let mut ran = 0usize;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).split(b'\n') {
                let line = line.with_context(|| format!("reading cargo test output for {}", r.path))?;
                let line = String::from_utf8_lossy(&line);
                println!("{line}");
                ran += tests_ran_in_line(&line).unwrap_or(0);
            }
        }
        let status = child
            .wait()
            .with_context(|| format!("waiting for cargo test for {}", r.path))?;
        if row_green(status.success(), ran) {
            green += 1;
        } else if status.success() {
            red.push(format!("{} (ran no tests)", r.path));
        } else {
            red.push(r.path.clone());
        }
    }
    for p in &red {
        println!("red: {p}");
    }
    println!("{}", summary_line(green, rows.len(), &args.tag, &args.backend));
    Ok(if red.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    #[test]
    fn committed_list_is_valid_and_complete() {
        let root = repo_root();
        let text = fs::read_to_string(root.join(LIST_PATH)).expect("conformance list");
        let list = parse(&text).expect("list parses");
        let files = physics_test_files(&root).expect("physics test files");
        let errs = validate(&list, Some(&root), Some(&files));
        assert!(errs.is_empty(), "{errs:#?}");
        assert!(list.row.iter().any(|r| r.tag == "alpha"));
        assert!(
            list.row.iter().any(|r| r.path.ends_with("tests/phys2_repros.rs")),
            "the A1 repro suite is a row"
        );
    }

    #[test]
    fn alpha_row_outside_alpha_set_is_rejected() {
        let list = parse(
            r#"
[[row]]
path = "a.rs"
kind = "physics"
package = "p"
tag = "alpha"
needs = ["bodies", "vehicle"]
owner_lane = "x"
"#,
        )
        .expect("parses");
        let errs = validate(&list, None, None);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("needs `vehicle`"));
    }

    #[test]
    fn unknown_vocabulary_and_missing_files_are_rejected() {
        let list = parse(
            r#"
[[row]]
path = "a.rs"
kind = "physics"
package = "p"
tag = "beta"
needs = ["wings"]
owner_lane = "x"
"#,
        )
        .expect("parses");
        let files: BTreeSet<String> = ["a.rs".to_string(), "b.rs".to_string()].into();
        let errs = validate(&list, None, Some(&files));
        assert!(errs.iter().any(|e| e.contains("unknown tag")));
        assert!(errs.iter().any(|e| e.contains("unknown capability")));
        assert!(errs.iter().any(|e| e.starts_with("b.rs")));
        assert!(!errs.iter().any(|e| e.starts_with("a.rs:")));
    }

    #[test]
    fn unknown_field_is_a_parse_error() {
        assert!(
            parse("[[row]]\npath='a'\nkind='physics'\npackage='p'\ntag='2d'\nneeds=['bodies']\nowner_lane='x'\nflavor=1\n")
                .is_err()
        );
    }

    fn row(run: &str, features: &[&str]) -> Row {
        Row {
            path: "a.rs".to_string(),
            kind: "physics".to_string(),
            package: "p".to_string(),
            run: Some(run.to_string()),
            tag: "alpha".to_string(),
            needs: vec!["bodies".to_string()],
            owner_lane: "x".to_string(),
            pending: false,
            notes: None,
            features: features.iter().map(|f| f.to_string()).collect(),
        }
    }

    #[test]
    fn a_row_that_runs_no_tests_is_not_green() {
        // `cargo test` exits 0 for a filter that matches nothing or a feature-gated empty file.
        let empty =
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s";
        assert_eq!(tests_ran_in_line(empty), Some(0));
        assert!(!row_green(true, 0));
        let ran = "test result: FAILED. 4 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out; finished in 1.20s";
        assert_eq!(tests_ran_in_line(ran), Some(5));
        assert!(row_green(true, 5));
        assert!(!row_green(false, 5));
        assert_eq!(tests_ran_in_line("running 0 tests"), None);
        assert_eq!(tests_ran_in_line("test foo ... ok"), None);
    }

    #[test]
    fn row_features_reach_the_cargo_command() {
        let r = row("--test suite set_order::", &["physics2d"]);
        assert_eq!(
            row_args(&r, None),
            [
                "test",
                "-p",
                "p",
                "--features",
                "physics2d",
                "--test",
                "suite",
                "set_order::"
            ]
        );
        assert_eq!(
            row_args(&r, Some("backend-x")),
            [
                "test",
                "-p",
                "p",
                "--features",
                "physics2d,backend-x",
                "--test",
                "suite",
                "set_order::"
            ]
        );
        assert_eq!(
            row_args(&row("--test t", &[]), None),
            ["test", "-p", "p", "--test", "t"]
        );
    }

    #[test]
    fn feature_gated_rows_name_their_features() {
        // A row whose file is `#![cfg(feature = "physics2d")]` ran zero tests without the feature
        // and counted green on the exit status.
        let root = repo_root();
        let text = fs::read_to_string(root.join(LIST_PATH)).expect("conformance list");
        let list = parse(&text).expect("list parses");
        for r in &list.row {
            let Ok(src) = fs::read_to_string(root.join(&r.path)) else {
                continue;
            };
            if src
                .lines()
                .any(|l| l.trim() == "#![cfg(feature = \"physics2d\")]")
            {
                assert!(
                    r.features.iter().any(|f| f == "physics2d"),
                    "{} is gated on physics2d but its row does not enable it",
                    r.path
                );
            }
        }
    }

    #[test]
    fn summary_line_reads_n_of_m() {
        assert_eq!(
            summary_line(3, 4, "alpha", "rapier"),
            "3 of 4 alpha files green (backend rapier)"
        );
    }
}
