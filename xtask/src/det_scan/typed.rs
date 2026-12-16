// SPDX-License-Identifier: MPL-2.0
//! The typed pass of `det-scan` (ADR-11128, KI-GP-002): the lockstep rules checked on the typed tree.
//!
//! The lexical scan reads text. It cannot see a receiver's type (`a.max(b)` with no `f32` token or
//! float literal on the line), a token a macro wrote (`larger!(a, b)` whose body is `$a.max($b)`), a
//! file the compiler pulls in (`#[path]`, `include!`, a build script's output), or a definition an
//! import hid (`use std::time::Instant as Clock`). This pass asks rustc for the typed HIR (THIR) of
//! every closure crate and lints that instead:
//!
//! - `cargo rustc --offline -p <crate> --lib|--bin <name> -- -Zunpretty=thir-flat`, with
//!   `RUSTC_BOOTSTRAP=1` (cargo hands rustc `--error-format=json`, so no `--color` may be added), prints every
//!   body of the crate after macro expansion with each
//!   expression's type, each called function's definition path (`core::f32::{impl#0}::max`) and its
//!   source span (`src/lib.rs:9:12: 9:15 (#4)`; the number in brackets is the syntax context, nonzero
//!   for a token a macro wrote);
//! - the reader matches definition paths, so `Ord::max` on `usize` and `f32::max` are different
//!   items, and reads a cast from its operand's type;
//! - a finding takes the same `// det-scan: allow(<rule>): <reason>` waiver as a lexical one, on its
//!   line or the line above, and a line the lexical scan reports, or a `[[pin]]` row names, is not
//!   reported twice;
//! - `hash_iteration` and `simd_type` are judged per line: in a file whose text names a hash container,
//!   the waiver or pin on the mention covers the mention, and the typed pass still reports each line that
//!   iterates one (an iterating method such as `values()`, or a value of a hash iterator type, which a
//!   `for` loop over the container makes); in a file whose text never names one (a container that
//!   arrives through a dependency or an alias) every typed use is reported. A SIMD-typed use is reported
//!   on every line the text pass did not report.
//!
//! The pass sees what the compiler compiles: each crate's default features, without `cfg(test)`. The
//! lexical scan stays as the pre-pass for everything else (another `cfg` branch, a rule that leaves
//! no typed trace). The dump is the pinned toolchain's text (1.99); a crate that does not compile, or
//! prints no typed tree, is a closure problem, never a silent pass.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result};

use super::carry::{CarryContext, CarryEntry, TargetKeyInput, WorkspaceGraph, collect_recorded_inputs};
use super::{
    Allow, Closure, FAST_MATH, FORBIDDEN_METHODS, Finding, GLAM_TRIG, Report, allow_for, blank_source,
    math_bypass_scope, package_name, rel_path,
};

/// Subdirectory inside the workspace target directory reserved for the typed pass's
/// `RUSTC_BOOTSTRAP=1` artifacts and carry store (ADR-15561).
pub(super) const TYPED_TARGET_SUBDIR: &str = "det-scan-typed";

/// Controls for [`scan_typed_with_options`] (ADR-15561).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedOptions {
    /// Reuse sealed clean target passes when all static and recorded inputs are unchanged.
    pub carry: bool,
    /// Optional base cargo target directory override (defaults to cargo's resolved target dir).
    /// The typed pass compiles into `<base>/det-scan-typed`.
    pub target_dir: Option<PathBuf>,
}

impl Default for TypedOptions {
    fn default() -> Self {
        Self {
            carry: true,
            target_dir: None,
        }
    }
}

/// What the typed pass linted (the `typed` object of the JSON report).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TypedStats {
    /// The closure rows whose typed tree was read: each `[[crate]]` path, and the crate that holds
    /// each `[[module]]` row.
    pub packages: Vec<String>,
    /// The crate targets linted (the library and each binary).
    pub targets: usize,
    /// The bodies read: functions, closures, constants and statics, after macro expansion.
    pub bodies: usize,
    /// The expressions read; zero with bodies read means the dump format moved with the toolchain.
    pub expressions: usize,
    /// The function uses the rules looked at: calls, and functions passed as values.
    pub calls: usize,
    /// How many of `targets` were satisfied from the sealed carry store without invoking `cargo rustc`.
    pub carried_targets: usize,
}

impl TypedStats {
    /// The stats as one JSON value.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "packages": self.packages,
            "targets": self.targets,
            "bodies": self.bodies,
            "expressions": self.expressions,
            "calls": self.calls,
            "carried_targets": self.carried_targets,
        })
    }
}

/// A source file the compiler named: its lines, its line comments, and the rules the text pass reports
/// on some live line of it (waivers aside).
struct Source {
    lines: Vec<String>,
    comments: BTreeMap<usize, String>,
    lexical_rules: BTreeSet<&'static str>,
}

/// The standard hash containers' methods that walk the entries, in the container's per-process order.
const HASH_ITERATING_METHODS: &[&str] = &[
    "iter",
    "iter_mut",
    "keys",
    "values",
    "values_mut",
    "into_iter",
    "drain",
    "into_keys",
    "into_values",
    "extract_if",
    "difference",
    "symmetric_difference",
    "intersection",
    "union",
];

/// The standard hash containers' iterator types, by module and name: a value of one of these types
/// is an iteration in the container's per-process order.
const HASH_ITERATOR_TYPES: &[(&str, &[&str])] = &[
    (
        "hash_map::",
        &[
            "Iter",
            "IterMut",
            "IntoIter",
            "Keys",
            "Values",
            "ValuesMut",
            "IntoKeys",
            "IntoValues",
            "Drain",
            "ExtractIf",
        ],
    ),
    (
        "hash_set::",
        &[
            "Iter",
            "IntoIter",
            "Drain",
            "ExtractIf",
            "Difference",
            "SymmetricDifference",
            "Intersection",
            "Union",
        ],
    ),
];

/// Returns the isolated target directory used by the typed pass (`<target>/det-scan-typed`,
/// ADR-15561). Isolating `RUSTC_BOOTSTRAP=1` invocations keeps build-script fingerprints in the
/// workspace's main target directory (`proc-macro2`, `thiserror`) untouched.
#[must_use]
pub fn typed_target_directory(root: &Path) -> Option<PathBuf> {
    target_directory(root).map(|dir| isolated_typed_target(&dir))
}

fn isolated_typed_target(base: &Path) -> PathBuf {
    if base.file_name().is_some_and(|n| n == TYPED_TARGET_SUBDIR) {
        base.to_path_buf()
    } else {
        base.join(TYPED_TARGET_SUBDIR)
    }
}

/// Adds the typed pass over `closure` to `report`, which already holds the lexical findings.
///
/// A finding the lexical pass has at the same file, line and rule is not repeated, a line a `[[pin]]`
/// row names is left to the lexical pass, and every other finding takes a reasoned waiver on its
/// line or the line above. A crate that does not compile is a closure problem.
pub fn scan_typed(root: &Path, closure: &Closure, report: &mut Report) -> Result<()> {
    let env_no_carry = std::env::var_os("REGIA_DET_SCAN_NO_CARRY").is_some_and(|v| v == "1");
    let options = TypedOptions {
        carry: !env_no_carry,
        ..TypedOptions::default()
    };
    scan_typed_with_options(root, closure, report, &options)
}

/// Runs [`scan_typed`] with explicit [`TypedOptions`] (carry control and optional base target dir).
pub fn scan_typed_with_options(
    root: &Path,
    closure: &Closure,
    report: &mut Report,
    options: &TypedOptions,
) -> Result<()> {
    // (crate directory, the module row's path when the crate is not lockstep as a whole)
    let mut units: Vec<(String, Option<Vec<String>>)> = closure
        .crates
        .iter()
        .map(|krate| (krate.path.clone(), None))
        .collect();
    for module in &closure.modules {
        let Some(dir) = crate_dir(root, &root.join(&module.path)) else {
            continue; // the lexical pass reports a missing module path
        };
        let dir = rel_path(root, &dir);
        if let Some((_, under)) = units.iter_mut().find(|(d, _)| *d == dir) {
            if let Some(paths) = under {
                paths.push(module.path.clone());
            }
        } else {
            units.push((dir, Some(vec![module.path.clone()])));
        }
    }
    let math_module = Path::new(&closure.math_module);
    let bypass = math_bypass(root, closure);
    let mut seen: BTreeSet<(String, usize, &'static str)> = report
        .findings
        .iter()
        .map(|f| (f.file.clone(), f.line, f.rule))
        .collect();
    let mut sources: BTreeMap<String, Option<Source>> = BTreeMap::new();
    // The compiler prints a build script's output under the resolved root (`/private/var/..` on
    // macOS when the root was given as `/var/..`), so both spellings map to the same relative path.
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    let graph = WorkspaceGraph::load(root, options.target_dir.as_deref());
    let base_target = options
        .target_dir
        .clone()
        .or_else(|| graph.as_ref().map(|g| g.target_directory.clone()))
        .or_else(|| target_directory(root));
    let typed_target = base_target.as_deref().map(isolated_typed_target);

    // `CARGO_TARGET_DIR` or `build.target-dir` can put build-script output outside the root; such a
    // file keeps its absolute name, and its source (and waivers) are read from the target directory.
    let mut build_dirs = Vec::new();
    for dir in base_target.iter().chain(typed_target.iter()) {
        build_dirs.push(dir.clone());
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if !build_dirs.contains(&canonical) {
            build_dirs.push(canonical);
        }
    }

    let mut carry_ctx = typed_target
        .as_deref()
        .and_then(|tt| CarryContext::load(root, tt, closure));

    for (dir, under) in &units {
        let Some(name) = package_name(&root.join(dir)) else {
            report.problems.push(format!(
                "typed pass: `{dir}` has no readable Cargo.toml with a package name"
            ));
            continue;
        };
        let pkg_dir = root.join(dir);
        let targets = if let Some(pkg) = graph.as_ref().and_then(|g| g.package_at(&pkg_dir)) {
            pkg.targets.clone()
        } else {
            match targets(&pkg_dir) {
                Ok(targets) => targets,
                Err(error) => {
                    report.problems.push(format!("typed pass: `{dir}`: {error:#}"));
                    continue;
                }
            }
        };
        if targets.is_empty() {
            report.problems.push(format!(
                "typed pass: `{dir}` has no library or binary target to lint"
            ));
            continue;
        }
        let transitive_pkgs = graph.as_ref().and_then(|g| g.transitive_local_packages(&pkg_dir));
        let mut first = true;
        for target in &targets {
            let entry_id = format!("{dir}::{}", target.label());
            let carry_key = match (
                carry_ctx.as_mut(),
                base_target.as_deref(),
                transitive_pkgs.as_deref(),
            ) {
                (Some(ctx), Some(base), Some(pkgs)) => ctx.target_key(&TargetKeyInput {
                    root,
                    base_target: base,
                    dir,
                    package_name: &name,
                    target,
                    under: under.as_deref(),
                    transitive_pkgs: pkgs,
                }),
                _ => None,
            };

            if options.carry
                && let (Some(ctx), Some(key)) = (carry_ctx.as_ref(), carry_key.as_deref())
                && let Some(cached) = ctx.lookup(root, &entry_id, key)
            {
                report.typed.targets += 1;
                report.typed.carried_targets += 1;
                report.typed.bodies += cached.bodies;
                report.typed.expressions += cached.expressions;
                report.typed.calls += cached.calls;
                if first {
                    report.typed.packages.push(dir.clone());
                    first = false;
                }
                continue;
            }

            let mut reader = Reader::new(under.clone(), math_module);
            reader.bypass = bypass.clone();
            if let Err(error) = dump(root, &name, target, typed_target.as_deref(), &mut |line| {
                reader.line(line)
            }) {
                report.problems.push(format!(
                    "typed pass: `{dir}` {} did not lint: {error}",
                    target.label()
                ));
                continue;
            }
            let (hits, stats, span_files) = reader.finish_with_files();
            if stats.bodies == 0 {
                report.problems.push(format!(
                    "typed pass: `{dir}` {} printed no typed tree (is the pinned toolchain installed?)",
                    target.label()
                ));
                continue;
            }
            if stats.expressions == 0 {
                report.problems.push(format!(
                    "typed pass: `{dir}` {} printed {} bodies and no expression: the dump format moved with \
                     the toolchain, update xtask/src/det_scan/typed.rs",
                    target.label(),
                    stats.bodies
                ));
                continue;
            }
            report.typed.targets += 1;
            report.typed.bodies += stats.bodies;
            report.typed.expressions += stats.expressions;
            report.typed.calls += stats.calls;
            if first {
                report.typed.packages.push(dir.clone());
                first = false;
            }
            let mut target_had_finding = false;
            for hit in hits {
                let Hit {
                    file,
                    line,
                    rule,
                    what,
                    iterates,
                } = hit;
                let file = rooted(root, &canonical_root, &file);
                if seen.contains(&(file.clone(), line, rule)) {
                    target_had_finding = true;
                    continue;
                }
                let source = sources
                    .entry(file.clone())
                    .or_insert_with(|| read_source(root, &build_dirs, &file));
                let raw = source
                    .as_ref()
                    .and_then(|s| line.checked_sub(1).and_then(|i| s.lines.get(i)))
                    .map_or(String::new(), |l| l.trim().to_owned());
                let comment = source
                    .as_ref()
                    .and_then(|s| s.comments.get(&line))
                    .map_or("", String::as_str);
                let above = source
                    .as_ref()
                    .and_then(|s| s.comments.get(&line.saturating_sub(1)))
                    .map(String::as_str);
                let allow = allow_for(comment, above, rule);
                // A hash container the text names is judged at its mention; what the typed tree adds
                // in that file is each line that iterates it. The last use of `source` is here, so
                // the map is free again below.
                let mention_judged_by_text = rule == "hash_iteration"
                    && !iterates
                    && source.as_ref().is_some_and(|s| s.lexical_rules.contains(&rule));
                if mention_judged_by_text {
                    continue;
                }
                let text = if raw.is_empty() { what.clone() } else { raw };
                if closure
                    .pin
                    .iter()
                    .any(|p| p.path == file && p.text == text && p.rule == rule)
                {
                    continue; // the lexical pass matched the pin once already
                }
                if matches!(allow, Allow::NoReason) {
                    target_had_finding = true;
                    let key = (file.clone(), line, "allow_without_reason");
                    if seen.insert(key.clone()) {
                        report.findings.push(Finding {
                            file: key.0,
                            line,
                            rule: "allow_without_reason",
                            what: rule.to_owned(),
                            text: text.clone(),
                        });
                    }
                }
                // A second target that compiles the same file reports the same line once.
                if !matches!(allow, Allow::Waived) {
                    target_had_finding = true;
                    if seen.insert((file.clone(), line, rule)) {
                        report.findings.push(Finding {
                            file,
                            line,
                            rule,
                            what,
                            text,
                        });
                    }
                }
            }

            if !target_had_finding
                && let (Some(ctx), Some(key), Some(tt), Some(pkgs)) = (
                    carry_ctx.as_mut(),
                    carry_key,
                    typed_target.as_deref(),
                    transitive_pkgs.as_deref(),
                )
                && let Some(recorded) = collect_recorded_inputs(root, &canonical_root, tt, &span_files, pkgs)
            {
                ctx.record(
                    entry_id,
                    CarryEntry {
                        key,
                        bodies: stats.bodies,
                        expressions: stats.expressions,
                        calls: stats.calls,
                        recorded_files: recorded.files,
                        recorded_dirs: recorded.dirs,
                        recorded_env_vars: recorded.env_vars,
                    },
                );
            }
        }
    }

    if let Some(ctx) = carry_ctx.as_mut() {
        ctx.save();
    }
    Ok(())
}

/// The file as the report names it: an absolute path under the workspace root, as given or resolved
/// (`canonical_root`), becomes relative to it, and one outside it (a dependency's macro, the
/// compiler's own) stays absolute.
fn rooted(root: &Path, canonical_root: &Path, file: &str) -> String {
    let path = Path::new(file);
    match path
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(canonical_root))
    {
        Ok(relative) => rel_path(root, &root.join(relative)),
        Err(_) => file.to_owned(),
    }
}

/// Reads a source file under the root, or an absolute one under a build directory in `build_dirs`
/// (build-script output when the cargo target directory is outside the root); `None` for anything
/// else (a dependency's macro, the compiler's own macros, a generated file that is gone).
fn read_source(root: &Path, build_dirs: &[PathBuf], file: &str) -> Option<Source> {
    let path = root.join(file);
    let readable = if Path::new(file).is_absolute() {
        build_dirs.iter().any(|dir| path.starts_with(dir))
    } else {
        path.starts_with(root)
    };
    if !readable || !path.is_file() {
        return None; // a dependency's macro or the compiler's own: no source to quote or waive
    }
    let text = std::fs::read_to_string(path).ok()?;
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let (blanked, comments) = blank_source(&text);
    let live = super::without_test_items(&blanked);
    let mut lexical_rules = BTreeSet::new();
    for line in live.lines() {
        for (rule, _) in super::line_findings(line, false, false) {
            lexical_rules.insert(rule);
        }
    }
    Some(Source {
        lines,
        comments,
        lexical_rules,
    })
}

/// The cargo target directory of the workspace at `root`, as cargo resolves it (`CARGO_TARGET_DIR`,
/// `build.target-dir` or the default `target/`). `None` when `cargo metadata` fails: build output
/// outside the root is then reported without its source.
fn target_directory(root: &Path) -> Option<PathBuf> {
    let output = Command::new("cargo")
        .args(["metadata", "--offline", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    metadata["target_directory"].as_str().map(PathBuf::from)
}

/// The directory of the crate that holds `path`: the nearest ancestor with a `Cargo.toml`.
fn crate_dir(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()?.to_path_buf()
    };
    loop {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir);
        }
        if !dir.starts_with(root) || dir == root {
            return None;
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// A crate target the typed pass lints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// The library.
    Lib,
    /// One binary, by name.
    Bin(String),
}

impl Target {
    /// The cargo selector of the target.
    fn args(&self) -> Vec<String> {
        match self {
            Target::Lib => vec!["--lib".to_owned()],
            Target::Bin(name) => vec!["--bin".to_owned(), name.clone()],
        }
    }

    /// The target's name in a report line.
    pub(super) fn label(&self) -> String {
        match self {
            Target::Lib => "lib".to_owned(),
            Target::Bin(name) => format!("bin `{name}`"),
        }
    }
}

/// The library and the binaries of the crate in `dir`, read from its manifest. A binary that needs
/// features the crate does not enable by default is left out: cargo cannot select it.
fn targets(dir: &Path) -> Result<Vec<Target>> {
    let manifest = dir.join("Cargo.toml");
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(&manifest)
        .output()
        .context("running cargo metadata for typed targets")?;
    anyhow::ensure!(
        output.status.success(),
        "cargo metadata: {}",
        first_error(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("parsing typed target metadata")?;
    let canonical = manifest
        .canonicalize()
        .context("locating typed target manifest")?;
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| {
            packages.iter().find(|p| {
                p["manifest_path"]
                    .as_str()
                    .and_then(|path| Path::new(path).canonicalize().ok())
                    .is_some_and(|path| path == canonical)
            })
        })
        .context("cargo metadata did not list the typed target package")?;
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
    for target in package["targets"]
        .as_array()
        .context("package has no target metadata")?
    {
        let kinds = target["kind"].as_array().context("target has no kind metadata")?;
        if kinds.iter().any(|kind| kind == "bin") {
            let enabled = target["required-features"].as_array().is_none_or(|required| {
                required
                    .iter()
                    .all(|feature| feature.as_str().is_some_and(|feature| enabled.contains(feature)))
            });
            if enabled {
                out.push(Target::Bin(
                    target["name"].as_str().context("binary has no name")?.to_owned(),
                ));
            }
        } else if kinds.iter().any(|kind| {
            matches!(
                kind.as_str(),
                Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
            )
        }) {
            out.push(Target::Lib);
        }
    }
    Ok(out)
}

/// Prints the typed tree of one target through `line`. `Err` carries the compiler's first message.
fn dump(
    root: &Path,
    package: &str,
    target: &Target,
    typed_target: Option<&Path>,
    line: &mut dyn FnMut(&str),
) -> std::result::Result<(), String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.arg("rustc").arg("--offline").current_dir(root);
    if root.join("Cargo.lock").is_file() {
        command.arg("--locked");
    }
    if let Some(dir) = typed_target {
        command.arg("--target-dir").arg(dir);
        command.env("CARGO_TARGET_DIR", dir);
    }
    command.arg("-p").arg(package).args(target.args());
    // No `--color`: cargo hands rustc `--error-format=json`, and rustc refuses both. The dump is plain text.
    command.arg("--").arg("-Zunpretty=thir-flat");
    command
        .env("RUSTC_BOOTSTRAP", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| format!("cannot start cargo: {e}"))?;
    let stderr = child.stderr.take();
    let drain = thread::Builder::new()
        .name("det-scan-typed-stderr".to_owned())
        .spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut bytes);
            }
            bytes
        })
        .map_err(|e| format!("cannot start the stderr reader: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "cargo gave no stdout pipe".to_owned())?;
    for read in BufReader::new(stdout).lines() {
        let read = read.map_err(|e| format!("reading the typed tree: {e}"))?;
        line(&read);
    }
    let status = child.wait().map_err(|e| format!("waiting for cargo: {e}"))?;
    let stderr = drain.join().unwrap_or_default();
    if !status.success() {
        return Err(first_error(&stderr));
    }
    Ok(())
}

/// The first `error` lines of a compiler log, on one line.
fn first_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut out: String = text
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("error") || l.starts_with("Caused by"))
        .take(6)
        .collect::<Vec<_>>()
        .join(" | ");
    if out.is_empty() {
        out = text
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("the compiler exited with a failure and no message")
            .to_owned();
    }
    out.chars().take(800).collect()
}

/// A source location the compiler printed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    /// The file, as printed.
    file: String,
    /// One-based line.
    line: usize,
    /// The syntax context: nonzero for a token a macro wrote.
    ctxt: u32,
}

/// One typed hit, before waivers: where, which rule, and what matched.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hit {
    file: String,
    line: usize,
    rule: &'static str,
    what: String,
    /// For `hash_iteration`: the line walks a hash container (an iterating method or a value of a
    /// hash iterator type), not only names or looks one up.
    iterates: bool,
}

/// A `sort_by` call that waits for its comparator's body.
#[derive(Debug, Clone)]
struct PendingSort {
    span: Span,
    /// The comparator closure's definition path.
    closure: String,
}

/// One parsed expression.
#[derive(Debug, Clone)]
struct Expr {
    kind: String,
    /// The function this expression names or calls, a normalized definition path.
    def: Option<String>,
    /// The expression's type as printed (for a function item, its full type).
    ty: String,
    span: Span,
    /// `fun: eN` of a `Call`.
    callee: Option<usize>,
    /// `args: [..]` of a `Call`.
    args: Vec<usize>,
    /// `source: eN` of a `Cast`.
    source: Option<usize>,
    /// `value: eN` of a `Scope`.
    value: Option<usize>,
    /// `def_id: DefId(..)` of a `Closure`.
    closure: Option<String>,
    /// A `Call` names this function item as its `fun`.
    called: bool,
}

/// One body's expressions and the votes for the file it is written in.
#[derive(Debug, Default)]
struct Body {
    /// The body's definition path (`lib::host::{closure#1}`).
    def: String,
    exprs: Vec<Expr>,
    /// Votes for the file the body is written in (spans with syntax context 0).
    files: BTreeMap<String, usize>,
    /// Votes over every span: the file of the macro when the whole body is macro-generated.
    macro_files: BTreeMap<String, usize>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Field {
    #[default]
    None,
    Kind,
    Ty,
    Other,
}

/// The expression being read.
#[derive(Debug, Default)]
struct ExprState {
    indent: Option<usize>,
    open: bool,
    field: Field,
    kind: String,
    kind_def: Option<String>,
    ty_lines: Vec<String>,
    ty_def: Option<String>,
    /// The previous line opened a `FnDef(`: the next `DefId(` names the function.
    want_def: bool,
    callee: Option<usize>,
    args: Vec<usize>,
    in_args: bool,
    source: Option<usize>,
    value: Option<usize>,
    closure: Option<String>,
}

/// The typed `math_bypass` rule: a call into the math module's crate's `math` from a file
/// [`math_bypass_scope`] names.
#[derive(Debug, Clone)]
struct Bypass {
    /// The definition-path prefix of the math module, e.g. `regia_phys_core::math::`.
    prefix: String,
    /// The closure's `math_module`.
    math_module: String,
    /// The closure's `math_provider`.
    provider: String,
}

/// The [`Bypass`] of `closure`, when it names a `math_provider` and the math module's crate has a
/// readable package name.
fn math_bypass(root: &Path, closure: &Closure) -> Option<Bypass> {
    let provider = closure.math_provider.clone()?;
    let (src, _) = closure.math_module.rsplit_once('/')?;
    let dir = src.strip_suffix("/src")?;
    let name = package_name(&root.join(dir))?;
    // Cargo package names with hyphens lower to underscores in rustc `DefId` paths.
    let crate_name = name.replace('-', "_");
    Some(Bypass {
        prefix: format!("{crate_name}::math::"),
        math_module: closure.math_module.clone(),
        provider,
    })
}

/// The reader of a `-Zunpretty=thir-flat` dump.
struct Reader {
    /// Only bodies written under this path are lockstep code (a `[[module]]` row).
    under: Option<Vec<String>>,
    /// The one file allowed to call libm directly.
    math_module: PathBuf,
    /// The `math_bypass` rule, when the closure names a provider.
    bypass: Option<Bypass>,
    state: ExprState,
    body: Body,
    hits: Vec<Hit>,
    pending_sorts: Vec<PendingSort>,
    /// The closure bodies whose comparator calls `partial_cmp`.
    partial_cmp: BTreeSet<String>,
    /// All source files observed in expression spans during the dump.
    span_files: BTreeSet<String>,
    stats: TypedStats,
}

impl Reader {
    fn new(under: Option<Vec<String>>, math_module: &Path) -> Self {
        Self {
            under,
            math_module: math_module.to_path_buf(),
            bypass: None,
            state: ExprState::default(),
            body: Body::default(),
            hits: Vec::new(),
            pending_sorts: Vec::new(),
            partial_cmp: BTreeSet::new(),
            span_files: BTreeSet::new(),
            stats: TypedStats::default(),
        }
    }

    /// One line of the dump.
    fn line(&mut self, line: &str) {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let t = trimmed.trim_end();
        let Some(expr_indent) = self.state.indent else {
            if t == "Expr {" {
                self.state = ExprState {
                    indent: Some(indent),
                    open: true,
                    ..ExprState::default()
                };
            } else if indent == 0 && t.starts_with("DefId(") && t.ends_with("):") {
                self.end_body();
                self.body.def = normalize_def(t);
                self.stats.bodies += 1;
            }
            return;
        };
        if indent == expr_indent {
            // `},` closes the expression (its `span:` line already ended it).
            if self.state.open {
                self.end_expr(None);
            }
            self.state = ExprState::default();
            return;
        }
        if indent != expr_indent + 4 {
            self.nested(t);
            return;
        }
        if let Some(rest) = t.strip_prefix("kind: ") {
            self.state.field = Field::Kind;
            self.state.kind = rest
                .split([' ', ','])
                .next()
                .unwrap_or("")
                .trim_end_matches('{')
                .to_owned();
            self.state.kind_def = None;
            self.state.want_def = false;
        } else if let Some(rest) = t.strip_prefix("ty: ") {
            self.state.field = Field::Ty;
            self.state.ty_lines.clear();
            self.state.ty_def = None;
            self.state.want_def = false;
            self.ty_line(rest);
        } else if t.starts_with("temp_scope_id: ") {
            self.state.field = Field::Other;
        } else if let Some(rest) = t.strip_prefix("span: ") {
            let span = parse_span(rest);
            self.state.open = false;
            self.end_expr(span);
            self.state = ExprState::default();
        }
    }

    /// A line nested inside the field being read.
    fn nested(&mut self, t: &str) {
        match self.state.field {
            Field::Kind => {
                if self.state.want_def {
                    self.state.want_def = false;
                    if t.starts_with("DefId(") {
                        self.state.kind_def = Some(normalize_def(t));
                        return;
                    }
                }
                if t.starts_with("ty: FnDef(") {
                    self.state.want_def = true;
                } else if let Some(i) = t.strip_prefix("fun: ").and_then(expr_ref) {
                    self.state.callee = Some(i);
                } else if let Some(i) = t.strip_prefix("source: ").and_then(expr_ref) {
                    self.state.source = Some(i);
                } else if let Some(i) = t.strip_prefix("value: ").and_then(expr_ref) {
                    self.state.value = Some(i);
                } else if let Some(rest) = t
                    .strip_prefix("closure_id: DefId(")
                    .or_else(|| t.strip_prefix("def_id: DefId("))
                {
                    self.state.closure = Some(normalize_def(&format!("DefId({rest}")));
                } else if t == "args: [" {
                    self.state.in_args = true;
                } else if self.state.in_args {
                    if t == "]" {
                        self.state.in_args = false;
                    } else if let Some(i) = expr_ref(t) {
                        self.state.args.push(i);
                    }
                }
            }
            Field::Ty => {
                if self.state.want_def {
                    self.state.want_def = false;
                    if t.starts_with("DefId(") {
                        self.state.ty_def = Some(normalize_def(t));
                        return;
                    }
                }
                self.ty_line(t);
            }
            Field::None | Field::Other => {}
        }
    }

    /// A line of the expression's own type.
    fn ty_line(&mut self, t: &str) {
        if t.starts_with("FnDef(") {
            self.state.want_def = true;
        }
        self.state.ty_lines.push(t.to_owned());
    }

    /// Ends the expression being read; without a span it is dropped.
    fn end_expr(&mut self, span: Option<Span>) {
        let st = std::mem::take(&mut self.state);
        let Some(span) = span else {
            return;
        };
        self.span_files.insert(normalize_path(&span.file));
        let expr = Expr {
            kind: st.kind,
            def: st.ty_def.or(st.kind_def),
            // `ty: usize,`: the field's comma is not part of the type.
            ty: st.ty_lines.join(" ").trim().trim_end_matches(',').to_owned(),
            span,
            callee: st.callee,
            args: st.args,
            source: st.source,
            value: st.value,
            closure: st.closure,
            called: false,
        };
        if let Some(callee) = expr.callee
            && let Some(callee) = self.body.exprs.get_mut(callee)
        {
            callee.called = true;
        }
        if expr.span.ctxt == 0 {
            *self
                .body
                .files
                .entry(normalize_path(&expr.span.file))
                .or_default() += 1;
        }
        *self
            .body
            .macro_files
            .entry(normalize_path(&expr.span.file))
            .or_default() += 1;
        self.body.exprs.push(expr);
        self.stats.expressions += 1;
    }

    /// Whether a body written in `body_file` is lockstep code. A body with no span of its own is
    /// written entirely by a macro, and the dump does not say which module invoked it: it is kept,
    /// and reported on the macro's own line.
    fn keeps(&self, body_file: &str, own_file: bool) -> bool {
        self.under.as_ref().is_none_or(|paths| {
            !own_file
                || paths
                    .iter()
                    .any(|under| body_file == under || body_file.starts_with(&format!("{under}/")))
        })
    }

    /// Lints the body that just ended.
    fn end_body(&mut self) {
        let body = std::mem::take(&mut self.body);
        let Some(body_file) = body
            .files
            .iter()
            .max_by_key(|(_, n)| **n)
            .map(|(f, _)| f.clone())
            .or_else(|| {
                body.macro_files
                    .iter()
                    .max_by_key(|(_, n)| **n)
                    .map(|(f, _)| f.clone())
            })
        else {
            return;
        };
        let keep = self.keeps(&body_file, !body.files.is_empty());
        if body
            .exprs
            .iter()
            .any(|e| e.def.as_deref() == Some("core::cmp::PartialOrd::partial_cmp"))
        {
            self.partial_cmp.insert(body.def.clone());
        }
        for (index, expr) in body.exprs.iter().enumerate() {
            if !keep {
                continue;
            }
            if let Some((rule, what)) = type_rule(&expr.ty) {
                let iterates = rule == "hash_iteration" && hash_iterator_type(&expr.ty);
                self.push_hit(rule, what, &expr.span, iterates);
            }
            if expr.kind == "Cast"
                && let Some(source) = expr.source
                && let Some(source) = body.exprs.get(source)
                && (source.ty.starts_with("*const ") || source.ty.starts_with("*mut "))
                && matches!(
                    expr.ty.as_str(),
                    "usize" | "isize" | "u64" | "u32" | "u128" | "i64" | "i32" | "i128"
                )
            {
                self.push("address_order", "pointer cast to usize".to_owned(), &expr.span);
            }
            let Some(def) = expr.def.as_deref() else {
                continue;
            };
            if !expr.called {
                self.stats.calls += 1;
            }
            let found = call_rule(def, &expr.ty).or_else(|| self.bypass_rule(def));
            if expr.kind == "Call" {
                let at = body
                    .exprs
                    .get(expr.callee.unwrap_or(index))
                    .map_or(&expr.span, |c| &c.span);
                if let Some((rule, what)) = found
                    && !self.exempt(rule, at)
                {
                    let iterates = rule == "hash_iteration" && iterating_method(def);
                    self.push_hit(rule, what, at, iterates);
                }
                // `Vec` and `VecDeque` sorts resolve to the container's own `impl` when it has one,
                // otherwise through the slice; all three take the comparator as the second argument.
                let sort = matches!(def.rsplit("::").next(), Some("sort_by" | "sort_unstable_by"))
                    && ["::slice::{impl#", "::vec::{impl#", "::vec_deque::{impl#"]
                        .iter()
                        .any(|owner| def.contains(owner))
                    && def.starts_with("alloc::");
                if sort
                    && let Some(closure) = expr.args.get(1).and_then(|a| unscoped(&body, *a))
                    && let Some(closure) = &closure.closure
                {
                    self.pending_sorts.push(PendingSort {
                        span: expr.span.clone(),
                        closure: closure.clone(),
                    });
                }
            } else if !expr.called
                && let Some((rule, what)) = found
                && !self.exempt(rule, &expr.span)
            {
                let iterates = rule == "hash_iteration" && iterating_method(def);
                self.push_hit(rule, what, &expr.span, iterates);
            }
        }
    }

    /// `direct_libm` in the closure's math module is the one allowed libm boundary; `math_bypass` holds
    /// only in the files [`math_bypass_scope`] names.
    fn exempt(&self, rule: &'static str, at: &Span) -> bool {
        let file = normalize_path(&at.file);
        match rule {
            "direct_libm" => Path::new(&file) == self.math_module,
            "math_bypass" => !self
                .bypass
                .as_ref()
                .is_some_and(|b| math_bypass_scope(&b.math_module, Some(&b.provider), &file)),
            _ => false,
        }
    }

    /// `math_bypass` for a definition in the math module (or a child module of it).
    fn bypass_rule(&self, def: &str) -> Option<(&'static str, String)> {
        let bypass = self.bypass.as_ref()?;
        def.starts_with(&bypass.prefix)
            .then(|| ("math_bypass", "math::".to_owned()))
    }

    fn push(&mut self, rule: &'static str, what: String, at: &Span) {
        self.push_hit(rule, what, at, false);
    }

    /// Records one hit per file, line and rule; a line that iterates keeps that mark whichever of its
    /// expressions came first.
    fn push_hit(&mut self, rule: &'static str, what: String, at: &Span, iterates: bool) {
        let file = normalize_path(&at.file);
        if let Some(hit) = self
            .hits
            .iter_mut()
            .find(|h| h.file == file && h.line == at.line && h.rule == rule)
        {
            hit.iterates |= iterates;
        } else {
            self.hits.push(Hit {
                file,
                line: at.line,
                rule,
                what,
                iterates,
            });
        }
    }

    /// Ends the last body, resolves the deferred sorts and hands over the hits and the stats.
    #[cfg(test)]
    fn finish(self) -> (Vec<Hit>, TypedStats) {
        let (hits, stats, _) = self.finish_with_files();
        (hits, stats)
    }

    /// Ends the last body, resolves deferred sorts, and returns hits, stats, and all observed span files.
    fn finish_with_files(mut self) -> (Vec<Hit>, TypedStats, BTreeSet<String>) {
        self.end_body();
        for sort in std::mem::take(&mut self.pending_sorts) {
            if self.partial_cmp.contains(&sort.closure) {
                self.push("float_sort", "partial_cmp sort comparator".to_owned(), &sort.span);
            }
        }
        (
            std::mem::take(&mut self.hits),
            self.stats,
            std::mem::take(&mut self.span_files),
        )
    }
}

/// `e12,` names expression 12 of the body.
/// The expression at `index`, looked through the `Scope` wrappers rustc puts around an argument
/// (a closure passed by value is `Scope { value: eN }` around the `Closure`).
fn unscoped(body: &Body, mut index: usize) -> Option<&Expr> {
    // Each `Scope` names an earlier expression, so the walk ends; the bound guards a malformed dump.
    for _ in 0..=body.exprs.len() {
        let expr = body.exprs.get(index)?;
        match (expr.kind.as_str(), expr.value) {
            ("Scope", Some(value)) => index = value,
            _ => return Some(expr),
        }
    }
    None
}

fn expr_ref(t: &str) -> Option<usize> {
    t.trim().trim_end_matches(',').strip_prefix('e')?.parse().ok()
}

/// A file path as the compiler printed it, with `/` separators and without `.` or `..` components
/// (`a/../b` is `b`). An absolute path stays absolute: the caller keeps it only when it is under the
/// root, and names a dependency's macro or the compiler's own as it is.
fn normalize_path(file: &str) -> String {
    let file = file.replace('\\', "/");
    let absolute = file.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in file.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                if parts.pop().is_none() && !absolute {
                    parts.push("..");
                }
            }
            _ => parts.push(part),
        }
    }
    let joined = parts.join("/");
    if absolute { format!("/{joined}") } else { joined }
}

/// `DefId(2:565 ~ core[a909]::f32::{impl#0}::max),` becomes `core::f32::{impl#0}::max`.
fn normalize_def(text: &str) -> String {
    let path = match text.find("~ ") {
        Some(at) => &text[at + 2..],
        None => text.trim_start_matches("DefId("),
    };
    let path = path.trim_end_matches([')', ',', ':']);
    // A definition path ends where its generic arguments would start.
    let path = path.split("::<").next().unwrap_or(path);
    let mut out = String::with_capacity(path.len());
    let mut skip = false;
    for ch in path.chars() {
        match ch {
            '[' => skip = true,
            ']' => skip = false,
            _ if !skip => out.push(ch),
            _ => {}
        }
    }
    out
}

/// `src/lib.rs:9:12: 9:15 (#4),` becomes a [`Span`].
fn parse_span(text: &str) -> Option<Span> {
    let text = text.trim_end_matches([',', ' ']);
    let (place, ctxt) = match text.rsplit_once(" (#") {
        Some((place, n)) => (place, n.strip_suffix(')')?.parse::<u32>().ok()?),
        None => (text, 0),
    };
    let (loc, _end) = place.rsplit_once(": ")?;
    // `loc` is `path:line:column`: the column goes first, so a Windows drive letter stays in the path.
    let (path_line, col) = loc.rsplit_once(':')?;
    let (path, line) = path_line.rsplit_once(':')?;
    let line: usize = line.parse().ok()?;
    // The column is checked, not kept: a finding is reported by line.
    col.parse::<usize>().ok()?;
    Some(Span {
        file: path.to_owned(),
        line,
        ctxt,
    })
}

/// The glam scalar type that owns a function in module `geom` of the `f32` or `f64` module.
fn glam_type(float: &str, geom: &str) -> Option<&'static str> {
    Some(match (float, geom) {
        ("f32", "vec2") => "Vec2",
        ("f64", "vec2") => "DVec2",
        ("f32", "vec3") => "Vec3",
        ("f64", "vec3") => "DVec3",
        ("f64", "vec4") => "DVec4",
        ("f32", "mat3") => "Mat3",
        ("f64", "mat3") => "DMat3",
        ("f64", "mat2") => "DMat2",
        ("f64", "mat4") => "DMat4",
        ("f64", "quat") => "DQuat",
        ("f32", "affine3") => "Affine3",
        ("f64", "affine3") => "DAffine3",
        ("f64", "affine2") => "DAffine2",
        _ => return None,
    })
}

/// Whether a name list holds `name`.
fn listed(list: &[&str], name: &str) -> bool {
    list.contains(&name)
}

/// The rule a function breaks, from its definition path (normalized) and its type: a call's result
/// type, or a function value's full type.
fn call_rule(def: &str, ty: &str) -> Option<(&'static str, String)> {
    let segs: Vec<&str> = def.split("::").collect();
    let name = segs.last().copied().unwrap_or("");
    let back = |n: usize| {
        segs.len()
            .checked_sub(n)
            .and_then(|i| segs.get(i))
            .copied()
            .unwrap_or("")
    };
    let krate = segs.first().copied().unwrap_or("");
    // The immediate parent: an impl block, a trait, or the module of a free function.
    let parent = back(2);
    // The module of an impl block, or the crate of a free function.
    let grand = back(3);
    let is_std = matches!(krate, "core" | "std" | "alloc");
    let inherent = parent.starts_with("{impl#");

    if is_std && inherent && matches!(grand, "f32" | "f64") && listed(FORBIDDEN_METHODS, name) {
        return Some(("std_float_fn", name.to_owned()));
    }
    if is_std && parent == "Float" && grand == "float" && listed(FORBIDDEN_METHODS, name) {
        return Some(("std_float_fn", name.to_owned()));
    }
    if krate == "glam"
        && inherent
        && let Some(scalar) = glam_type(back(segs.len().saturating_sub(1)), grand)
        && GLAM_TRIG
            .iter()
            .any(|(t, methods)| *t == scalar && listed(methods, name))
    {
        return Some(("glam_trig", format!("{scalar}::{name}")));
    }
    if krate == "libm" {
        return Some(("direct_libm", "libm::".to_owned()));
    }
    if name.starts_with("algebraic_") || (is_std && listed(FAST_MATH, name)) {
        return Some(("fast_math", name.to_owned()));
    }
    if name == "parse" && ty.contains("Result<f64,") {
        return Some(("f64_parse", "f64 parse".to_owned()));
    }
    if krate == "chrono" {
        return Some(("wall_clock", "chrono".to_owned()));
    }
    if krate == "std" && grand == "time" && inherent && name == "now" {
        let what = if ty.contains("::time::Instant") {
            "Instant::now"
        } else if ty.contains("SystemTime") {
            "SystemTime::now"
        } else {
            "time::now"
        };
        return Some(("wall_clock", what.to_owned()));
    }
    if parent == "OffsetDateTime" && matches!(name, "now" | "now_utc" | "now_local") {
        return Some(("wall_clock", format!("OffsetDateTime::{name}")));
    }
    if krate == "getrandom" || krate == "fastrand" {
        return Some(("os_random", krate.to_owned()));
    }
    if krate == "rand" && matches!(name, "random" | "rng" | "thread_rng") {
        return Some(("os_random", format!("rand::{name}")));
    }
    if krate == "std" && grand == "random_state" && inherent && matches!(name, "new" | "build" | "from_keys")
    {
        return Some(("os_random", "RandomState".to_owned()));
    }
    if krate == "std"
        && parent == "env"
        && matches!(
            name,
            "var" | "var_os" | "vars" | "vars_os" | "args" | "args_os" | "current_dir" | "current_exe"
        )
    {
        return Some(("env_read", format!("env::{name}")));
    }
    if krate == "std"
        && (parent == "thread" || grand == "thread")
        && (name == "spawn" || name == "spawn_scoped" || (name == "new" && ty.contains("thread::Builder")))
    {
        return Some(("thread_spawn", "thread::spawn".to_owned()));
    }
    if krate == "tokio" && def.ends_with("::task::spawn::spawn") {
        return Some(("thread_spawn", "tokio::spawn".to_owned()));
    }
    if krate == "std" && def.contains("::collections::hash::map::{impl#") {
        return Some(("hash_iteration", "HashMap".to_owned()));
    }
    if krate == "std" && def.contains("::collections::hash::set::{impl#") {
        return Some(("hash_iteration", "HashSet".to_owned()));
    }
    if krate == "rayon" {
        return Some(("rayon", "rayon".to_owned()));
    }
    if is_std && parent == "ptr" && matches!(name, "addr" | "addr_mut") {
        return Some(("address_order", "ptr::addr".to_owned()));
    }
    if krate == "alloc" && grand == "sync" && inherent && name == "as_ptr" {
        return Some(("address_order", "Arc::as_ptr".to_owned()));
    }
    if is_std && (def.contains("::simd::") || def.contains("::arch::")) {
        return Some(("simd_type", name.to_owned()));
    }
    None
}

/// Whether `def` is a standard hash container method that walks the entries.
fn iterating_method(def: &str) -> bool {
    (def.contains("::collections::hash::map::{impl#") || def.contains("::collections::hash::set::{impl#"))
        && def
            .rsplit("::")
            .next()
            .is_some_and(|name| HASH_ITERATING_METHODS.contains(&name))
}

/// Whether `ty` is (a reference to) a standard hash container's iterator type.
fn hash_iterator_type(ty: &str) -> bool {
    HASH_ITERATOR_TYPES.iter().any(|(module, names)| {
        names.iter().any(|name| {
            let short = format!("{module}{name}<");
            let long = format!("hash::{}{name}<", module.replace("hash_", ""));
            ty.contains(&short) || ty.contains(&long)
        })
    })
}

/// glam's SIMD-backed scalar types, by the module and type the definition path names.
const GLAM_SIMD_TYPES: &[&str] = &[
    "::vec3a::Vec3A",
    "::vec4::Vec4",
    "::quat::Quat",
    "::mat2::Mat2",
    "::mat3a::Mat3A",
    "::mat4::Mat4",
    "::affine2::Affine2",
    "::affine3a::Affine3A",
    "::bvec3a::BVec3A",
    "::bvec4a::BVec4A",
];

/// The rule a type breaks: a hash container (its iteration order differs per process) or a SIMD
/// type, named by its definition path.
fn type_rule(ty: &str) -> Option<(&'static str, String)> {
    if ty.contains("collections::hash_map::") || ty.contains("std::collections::HashMap<") {
        return Some(("hash_iteration", "HashMap".to_owned()));
    }
    if ty.contains("collections::hash_set::") || ty.contains("std::collections::HashSet<") {
        return Some(("hash_iteration", "HashSet".to_owned()));
    }
    if ty.contains("::simd::Simd<") || ty.contains("std::arch::") {
        return Some(("simd_type", "Simd".to_owned()));
    }
    if ty.contains("glam::") {
        let found = GLAM_SIMD_TYPES.iter().find(|t| ty.contains(*t))?;
        return Some((
            "simd_type",
            found.rsplit("::").next().unwrap_or("glam").to_owned(),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn def_paths_lose_the_crate_disambiguator() {
        assert_eq!(
            normalize_def("DefId(2:565 ~ core[a909]::f32::{impl#0}::max),"),
            "core::f32::{impl#0}::max"
        );
        assert_eq!(
            normalize_def("DefId(0:5 ~ lib[6331]::generated::pick):"),
            "lib::generated::pick"
        );
        assert_eq!(
            normalize_def("DefId(1:6459 ~ std[c29f]::time::{impl#0}::now),"),
            "std::time::{impl#0}::now"
        );
    }

    #[test]
    fn spans_parse_with_and_without_a_macro_context() {
        let s = parse_span("src/lib.rs:9:12: 9:15 (#4),").expect("span");
        assert_eq!((s.file.as_str(), s.line, s.ctxt), ("src/lib.rs", 9, 4));
        let s = parse_span("src/../gen_rules.rs:3:11: 3:12 (#0)").expect("span");
        assert_eq!((s.line, s.ctxt), (3, 0));
        assert!(
            parse_span("src/lib.rs:x: 3:12 (#0),").is_none(),
            "a line number is a number"
        );
    }

    #[test]
    fn paths_normalize_their_components() {
        assert_eq!(
            normalize_path("crates/sim/src/../gen_rules.rs"),
            "crates/sim/gen_rules.rs"
        );
        assert_eq!(normalize_path("./a//b.rs"), "a/b.rs");
        assert_eq!(normalize_path("C:\\w\\a\\b.rs"), "C:/w/a/b.rs");
        assert_eq!(normalize_path("/w/a/../b.rs"), "/w/b.rs");
    }

    #[test]
    fn float_calls_are_typed_and_integer_ones_are_not() {
        for (path, what) in [
            ("core::f32::{impl#0}::max", "max"),
            ("std::f64::{impl#0}::min", "min"),
            ("core::f32::{impl#0}::clamp", "clamp"),
            ("core::f32::{impl#0}::sqrt", "sqrt"),
            ("core::f32::{impl#0}::powi", "powi"),
            ("core::float::Float::max", "max"),
        ] {
            assert_eq!(
                call_rule(path, "f32"),
                Some(("std_float_fn", what.to_owned())),
                "{path}"
            );
        }
        for path in [
            "core::cmp::Ord::max",
            "core::cmp::impls::{impl#0}::max",
            "core::iter::traits::iterator::Iterator::max",
            "core::f32::{impl#0}::abs",
            "core::f32::{impl#0}::from_bits",
            "core::f32::{impl#0}::total_cmp",
            "core::f32::{impl#0}::rem_euclid",
            "core::cmp::PartialOrd::partial_cmp",
        ] {
            assert_eq!(call_rule(path, "f32"), None, "{path}");
        }
    }

    #[test]
    fn host_rules_match_definition_paths() {
        let rule = |def: &str, ty: &str| call_rule(def, ty);
        assert_eq!(
            rule("std::time::{impl#0}::now", "std::time::Instant"),
            Some(("wall_clock", "Instant::now".to_owned()))
        );
        assert_eq!(
            rule("std::time::{impl#1}::now", "std::time::SystemTime"),
            Some(("wall_clock", "SystemTime::now".to_owned()))
        );
        assert_eq!(
            rule("std::env::var", ""),
            Some(("env_read", "env::var".to_owned()))
        );
        assert_eq!(
            rule("std::thread::spawn", ""),
            Some(("thread_spawn", "thread::spawn".to_owned()))
        );
        assert_eq!(
            rule("std::collections::hash::map::{impl#0}::values", ""),
            Some(("hash_iteration", "HashMap".to_owned()))
        );
        assert_eq!(
            rule("std::hash::random_state::{impl#0}::new", ""),
            Some(("os_random", "RandomState".to_owned()))
        );
        assert_eq!(
            rule("alloc::sync::{impl#0}::as_ptr", ""),
            Some(("address_order", "Arc::as_ptr".to_owned()))
        );
        assert_eq!(
            rule("core::ptr::addr", ""),
            Some(("address_order", "ptr::addr".to_owned()))
        );
        assert_eq!(
            rule("libm::sqrtf", ""),
            Some(("direct_libm", "libm::".to_owned()))
        );
        assert_eq!(
            rule("glam::f32::mat3::{impl#0}::from_rotation_y", ""),
            Some(("glam_trig", "Mat3::from_rotation_y".to_owned()))
        );
        assert_eq!(rule("glam::f32::mat3::{impl#0}::from_cols", ""), None);
        assert_eq!(
            rule(
                "core::str::{impl#0}::parse",
                "core::result::Result<f64, core::num::error::ParseFloatError>"
            ),
            Some(("f64_parse", "f64 parse".to_owned()))
        );
        assert_eq!(
            rule(
                "core::str::{impl#0}::parse",
                "core::result::Result<f32, core::num::error::ParseFloatError>"
            ),
            None
        );
        assert_eq!(
            rule("std::thread::{impl#3}::new", "std::thread::Builder"),
            Some(("thread_spawn", "thread::spawn".to_owned()))
        );
        assert_eq!(
            rule("my_crate::time::{impl#0}::now", "my_crate::time::Clock"),
            None,
            "another crate's `now`"
        );
    }

    #[test]
    fn types_name_hash_containers_and_simd() {
        let rule = |ty: &str| type_rule(ty);
        assert_eq!(
            rule("&'{erased} std::collections::HashMap<u32, f32, std::hash::RandomState>"),
            Some(("hash_iteration", "HashMap".to_owned()))
        );
        assert_eq!(
            rule("alloc::collections::hash_map::Values<'_, u32, f32>"),
            Some(("hash_iteration", "HashMap".to_owned()))
        );
        assert_eq!(
            rule("glam::f32::vec3a::Vec3A"),
            Some(("simd_type", "Vec3A".to_owned()))
        );
        assert_eq!(
            rule("glam::f32::vec3::Vec3"),
            None,
            "a scalar glam type is allowed"
        );
        assert_eq!(rule("f32"), None);
    }

    /// The shape of a dump as rustc 1.99 prints it: a callee is a function item the call names, a
    /// macro's token carries a syntax context, and a cast reads its operand's type.
    const DUMP: &str = r#"DefId(0:7 ~ lib[6331]::step):
        Thir {
            exprs: [
                Expr {
                    kind: VarRef {
                        id: LocalVarId(
                            HirId(DefId(0:7 ~ lib[6331]::step).2),
                        ),
                    },
                    ty: f32,
                    temp_scope_id: 8,
                    span: src/lib.rs:14:11: 14:12 (#0),
                },
                Expr {
                    kind: ZstLiteral {
                        user_ty: None,
                    },
                    ty: FnDef(
                        DefId(2:565 ~ core[a909]::f32::{impl#0}::max),
                        Binder {
                            value: [],
                            bound_vars: [],
                        },
                    ),
                    temp_scope_id: 6,
                    span: src/lib.rs:9:12: 9:15 (#4),
                },
                Expr {
                    kind: Call {
                        ty: FnDef(
                            DefId(2:565 ~ core[a909]::f32::{impl#0}::max),
                            Binder {
                                value: [],
                                bound_vars: [],
                            },
                        ),
                        fun: e1,
                        args: [
                            e0,
                            e0,
                        ],
                        from_hir_call: true,
                        fn_span: src/lib.rs:9:12: 9:19 (#4),
                    },
                    ty: f32,
                    temp_scope_id: 6,
                    span: src/lib.rs:9:9: 9:19 (#4),
                },
                Expr {
                    kind: VarRef {
                        id: LocalVarId(
                            HirId(DefId(0:7 ~ lib[6331]::step).4),
                        ),
                    },
                    ty: *const f32,
                    temp_scope_id: 9,
                    span: src/lib.rs:15:5: 15:6 (#0),
                },
                Expr {
                    kind: Cast {
                        source: e3,
                    },
                    ty: usize,
                    temp_scope_id: 9,
                    span: src/lib.rs:15:5: 15:15 (#0),
                },
                Expr {
                    kind: ZstLiteral {
                        user_ty: None,
                    },
                    ty: FnDef(
                        DefId(1:6459 ~ std[c29f]::time::{impl#0}::now),
                        Binder {
                            value: [],
                            bound_vars: [],
                        },
                    ),
                    temp_scope_id: 10,
                    span: src/lib.rs:16:10: 16:13 (#0),
                },
                Expr {
                    kind: Call {
                        ty: FnDef(
                            DefId(1:6459 ~ std[c29f]::time::{impl#0}::now),
                            Binder {
                                value: [],
                                bound_vars: [],
                            },
                        ),
                        fun: e5,
                        args: [],
                        from_hir_call: true,
                        fn_span: src/lib.rs:16:5: 16:15 (#0),
                    },
                    ty: std::time::Instant,
                    temp_scope_id: 10,
                    span: src/lib.rs:16:5: 16:15 (#0),
                },
                Expr {
                    kind: ZstLiteral {
                        user_ty: None,
                    },
                    ty: FnDef(
                        DefId(2:1 ~ core[a909]::f32::{impl#0}::sin),
                        Binder {
                            value: [],
                            bound_vars: [],
                        },
                    ),
                    temp_scope_id: 11,
                    span: src/lib.rs:17:33: 17:36 (#0),
                },
            ],
        }
"#;

    /// Lints `dump` as a `[[module]]` row under `under` (or as a whole crate): `(rule, line, what)`.
    fn read(dump: &str, under: Option<&str>) -> (Vec<(&'static str, usize, String)>, TypedStats) {
        let mut reader = Reader::new(
            under.map(|path| vec![path.to_owned()]),
            Path::new("crates/sim/src/math.rs"),
        );
        for line in dump.lines() {
            reader.line(line);
        }
        let (hits, stats) = reader.finish();
        (
            hits.into_iter().map(|h| (h.rule, h.line, h.what)).collect(),
            stats,
        )
    }

    #[test]
    fn the_reader_lints_a_dump() {
        let (found, stats) = read(DUMP, None);
        let expected: Vec<(&'static str, usize, String)> = [
            ("std_float_fn", 9, "max"),
            ("address_order", 15, "pointer cast to usize"),
            ("wall_clock", 16, "Instant::now"),
            ("std_float_fn", 17, "sin"),
        ]
        .into_iter()
        .map(|(rule, line, what)| (rule, line, what.to_owned()))
        .collect();
        assert_eq!(found, expected);
        // Eight expressions name three function uses: two calls and one uncalled function value.
        // The callee item and its Call expression count together, not twice.
        assert_eq!((stats.bodies, stats.expressions, stats.calls), (1, 8, 3));
    }

    #[test]
    fn a_module_row_keeps_only_the_bodies_written_under_it() {
        let dump = DUMP.replace("src/lib.rs", "crates/net/src/lockstep/host.rs");
        assert_eq!(read(&dump, Some("crates/net/src/lockstep")).0.len(), 4);
        assert_eq!(read(&dump, Some("crates/net/src/lockstep/host.rs")).0.len(), 4);
        assert!(
            read(&dump, Some("crates/net/src/other")).0.is_empty(),
            "a body outside the module is not lockstep code"
        );
    }
    #[test]
    fn a_sort_whose_comparator_calls_partial_cmp_is_found_after_both_bodies() {
        // The shapes are rustc 1.99's: `Closure(ClosureExpr { closure_id: DefId(..), .. })` for the
        // comparator, `alloc::slice::{impl#0}::sort_by` for the call, the trait method by its definition.
        let comparator = r#"DefId(0:8 ~ lib[6331]::host::{closure#0}):
            Thir {
                exprs: [
                    Expr {
                        kind: ZstLiteral {
                            user_ty: None,
                        },
                        ty: FnDef(
                            DefId(2:39839 ~ core[a909]::cmp::PartialOrd::partial_cmp),
                            Binder {
                                value: [
                                    for<'a> fn(&'a f32, &'a f32) -> core::option::Option<std::cmp::Ordering>,
                                ],
                                bound_vars: [
                                    Region(
                                        BrNamed(DefId(2:68889 ~ core[a909]::cmp::PartialOrd::partial_cmp::'_)),
                                    ),
                                ],
                            },
                        ),
                        temp_scope_id: 1,
                        span: src/lib.rs:66:24: 66:36 (#0),
                    },
                ],
            }
"#;
        let sort = r#"DefId(0:9 ~ lib[6331]::host):
            Thir {
                exprs: [
                    Expr {
                        kind: VarRef {
                            id: LocalVarId(
                                HirId(DefId(0:9 ~ lib[6331]::host).2),
                            ),
                        },
                        ty: &'{erased} mut [f32],
                        temp_scope_id: 1,
                        span: src/lib.rs:66:9: 66:11 (#0),
                    },
                    Expr {
                        kind: Closure(
                            ClosureExpr {
                                closure_id: DefId(0:8 ~ lib[6331]::host::{closure#0}),
                                args: Closure(
                                    [
                                        i16,
                                        Binder { value: extern "RustCall" fn((&'^0 f32, &'^1 f32)) -> std::cmp::Ordering, bound_vars: [Region(BrAnon), Region(BrAnon)] },
                                        (),
                                    ],
                                ),
                                upvars: [],
                                movability: None,
                                fake_reads: [],
                            },
                        ),
                        ty: {closure@src/lib.rs:66:15: 66:21},
                        temp_scope_id: 1,
                        span: src/lib.rs:66:15: 66:21 (#0),
                    },
                    Expr {
                        kind: ZstLiteral {
                            user_ty: None,
                        },
                        ty: FnDef(
                            DefId(3:7518 ~ alloc[12ca]::slice::{impl#0}::sort_by),
                            Binder {
                                value: [
                                    f32,
                                    Closure(
                                        DefId(0:8 ~ lib[6331]::host::{closure#0}),
                                        [
                                            i16,
                                            (),
                                        ],
                                    ),
                                ],
                                bound_vars: [],
                            },
                        ),
                        temp_scope_id: 1,
                        span: src/lib.rs:66:7: 66:14 (#0),
                    },
                    Expr {
                        kind: Call {
                            ty: FnDef(
                                DefId(3:7518 ~ alloc[12ca]::slice::{impl#0}::sort_by),
                                Binder {
                                    value: [],
                                    bound_vars: [],
                                },
                            ),
                            fun: e2,
                            args: [
                                e0,
                                e1,
                            ],
                            from_hir_call: false,
                            fn_span: src/lib.rs:66:7: 66:22 (#0),
                        },
                        ty: (),
                        temp_scope_id: 1,
                        span: src/lib.rs:66:5: 66:22 (#0),
                    },
                ],
            }
"#;
        let (found, stats) = read(&format!("{sort}{comparator}"), None);
        assert_eq!(
            (stats.bodies, stats.expressions),
            (2, 5),
            "both recorded bodies are present"
        );
        assert!(
            found
                .iter()
                .any(|(rule, line, _)| *rule == "float_sort" && *line == 66),
            "{found:?}"
        );
        let (found, _) = read(sort, None);
        assert!(
            found.is_empty(),
            "without the comparator's body nothing is known: {found:?}"
        );
        // An inherent sort on an owning container resolves to the container's own `impl`, not to the
        // slice's; the comparator rule is the same.
        for callee in [
            "alloc[12ca]::vec::{impl#0}::sort_by",
            "alloc[12ca]::collections::vec_deque::{impl#0}::sort_by",
            "alloc[12ca]::vec::{impl#0}::sort_unstable_by",
        ] {
            let owned = sort.replace("alloc[12ca]::slice::{impl#0}::sort_by", callee);
            let (found, _) = read(&format!("{owned}{comparator}"), None);
            assert!(
                found
                    .iter()
                    .any(|(rule, line, _)| *rule == "float_sort" && *line == 66),
                "{callee}: {found:?}"
            );
        }
        // rustc wraps a closure passed by value in a `Scope`: the call's argument names the scope.
        let closure_end = "span: src/lib.rs:66:15: 66:21 (#0),\n                    },\n";
        let scope = r#"                    Expr {
                        kind: Scope {
                            region_scope: Node(8),
                            hir_id: HirId(DefId(0:9 ~ lib[6331]::host).8),
                            value: e1,
                        },
                        ty: {closure@src/lib.rs:66:15: 66:21},
                        temp_scope_id: 8,
                        span: src/lib.rs:66:15: 66:21 (#0),
                    },
"#;
        let scoped = sort
            .replacen(closure_end, &format!("{closure_end}{scope}"), 1)
            .replace("fun: e2,", "fun: e3,")
            .replace(
                "                                e1,\n",
                "                                e2,\n",
            );
        let (found, stats) = read(&format!("{scoped}{comparator}"), None);
        assert_eq!(stats.expressions, 6, "the scope is read: {scoped}");
        assert!(
            found
                .iter()
                .any(|(rule, line, _)| *rule == "float_sort" && *line == 66),
            "a scoped comparator: {found:?}"
        );
        let other = sort.replace(
            "alloc[12ca]::slice::{impl#0}::sort_by",
            "lib[6331]::Ranking::sort_by",
        );
        let (found, _) = read(&format!("{other}{comparator}"), None);
        assert!(
            found.is_empty(),
            "a crate's own `sort_by` is not a standard sort: {found:?}"
        );
    }

    /// A root reached through a symlink (macOS's `/var` is `/private/var`): the compiler prints a
    /// build script's output under the resolved path, and it is still reported relative to the root.
    #[cfg(unix)]
    #[test]
    fn a_file_under_the_resolved_root_is_reported_relative_to_it() {
        let base = std::env::temp_dir().join(format!("regia-typed-rooted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        let out = real.join("target/debug/build/sim-0/out");
        std::fs::create_dir_all(&out).expect("create the fixture directories");
        std::fs::write(out.join("table.rs"), "pub fn t() {}\n").expect("write the fixture file");
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("create the root symlink");
        let canonical = link.canonicalize().expect("resolve the root");
        let printed = canonical.join("target/debug/build/sim-0/out/table.rs");
        let printed = printed.to_str().expect("a UTF-8 fixture path");
        let file = rooted(&link, &canonical, printed);
        assert_eq!(file, "target/debug/build/sim-0/out/table.rs");
        assert!(
            read_source(&link, &[], &file).is_some(),
            "the source is found from the root"
        );
        assert_eq!(
            rooted(&link, &canonical, "/rustc/abc/library/core/src/macros.rs"),
            "/rustc/abc/library/core/src/macros.rs",
            "a path outside the root stays absolute"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Build-script output under a target directory outside the root (`CARGO_TARGET_DIR`) is read
    /// from that directory, so its waivers apply; other absolute paths are never read.
    #[test]
    fn generated_source_in_an_outside_target_dir_is_read() {
        let base = std::env::temp_dir().join(format!("regia-typed-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ws");
        let target = base.join("target");
        let out = target.join("debug/build/sim-0/out");
        std::fs::create_dir_all(&root).expect("create the fixture root");
        std::fs::create_dir_all(&out).expect("create the fixture target directory");
        let table = out.join("table.rs");
        std::fs::write(&table, "pub fn t() {}\n").expect("write the generated file");
        let other = base.join("elsewhere.rs");
        std::fs::write(&other, "pub fn e() {}\n").expect("write the unrelated file");
        let table = table.to_str().expect("a UTF-8 fixture path");
        let other = other.to_str().expect("a UTF-8 fixture path");
        let build_dirs = [target];
        assert!(
            read_source(&root, &build_dirs, table).is_some(),
            "generated output under the target directory is read"
        );
        assert!(
            read_source(&root, &[], table).is_none(),
            "an absolute path is not read without a build directory to hold it"
        );
        assert!(
            read_source(&root, &build_dirs, other).is_none(),
            "an absolute path outside the target directory is not read"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_hash_iterator_type_marks_an_iteration() {
        for ty in [
            "std::collections::hash_map::Values<'{erased}, u32, f32>",
            "std::collections::hash_map::IntoIter<&'{erased} str, usize>",
            "&'{erased} mut std::collections::hash_map::IterMut<'{erased}, u32, f32>",
            "std::collections::hash_set::Iter<'{erased}, u32>",
            "std::collections::hash_set::Union<'{erased}, u32, std::hash::RandomState>",
        ] {
            assert!(hash_iterator_type(ty), "{ty}");
        }
        for ty in [
            "&'{erased} std::collections::HashMap<u32, f32>",
            "std::collections::hash_map::Entry<'{erased}, u32, f32>",
            "std::option::Option<&'{erased} f32>",
            "std::collections::btree_map::Values<'{erased}, u32, f32>",
        ] {
            assert!(!hash_iterator_type(ty), "{ty}");
        }
        assert!(iterating_method("std::collections::hash::map::{impl#2}::values"));
        assert!(iterating_method("std::collections::hash::set::{impl#1}::drain"));
        assert!(!iterating_method("std::collections::hash::map::{impl#2}::get"));
        assert!(!iterating_method("std::collections::hash::map::{impl#2}::len"));
    }

    /// ADR-14219: the typed `math_bypass` rule takes its prefix from the math module's package and
    /// holds only in the files the lexical scope names; `direct_libm` keeps its own exemption.
    #[test]
    fn math_bypass_holds_only_in_the_scanned_files() {
        let dir = regia_test_utils::TempDir::new("det-scan-typed-bypass");
        let root: &Path = &dir;
        std::fs::create_dir_all(root.join("crates/k/src")).expect("mkdir");
        std::fs::write(root.join("crates/k/Cargo.toml"), "[package]\nname = \"k\"\n").expect("write");
        let closure: Closure = toml::from_str(
            "math_module = \"crates/k/src/math.rs\"\nmath_provider = \"crates/k/src/det_math.rs\"\n",
        )
        .expect("closure parses");
        let bypass = math_bypass(root, &closure).expect("a provider and a package name");
        assert_eq!(bypass.prefix, "k::math::");
        let off: Closure = toml::from_str("math_module = \"crates/k/src/math.rs\"\n").expect("parses");
        assert!(math_bypass(root, &off).is_none());

        let mut reader = Reader::new(None, Path::new("crates/k/src/math.rs"));
        assert_eq!(
            reader.bypass_rule("k::math::acos"),
            None,
            "off without a provider"
        );
        reader.bypass = Some(bypass);
        let hit = Some(("math_bypass", "math::".to_owned()));
        assert_eq!(reader.bypass_rule("k::math::acos"), hit);
        assert_eq!(reader.bypass_rule("k::math::cr_atan2f::atan2"), hit);
        assert_eq!(reader.bypass_rule("k::det_math::{impl#0}::acos"), None);
        assert_eq!(reader.bypass_rule("k::mathx::f"), None);
        assert_eq!(reader.bypass_rule("libm::acosf"), None);
        let at = |file: &str| Span {
            file: file.to_owned(),
            line: 1,
            ctxt: 0,
        };
        assert!(!reader.exempt("math_bypass", &at("crates/k/src/portable.rs")));
        assert!(!reader.exempt("math_bypass", &at("crates/k/src/./hash.rs")));
        assert!(reader.exempt("math_bypass", &at("crates/k/src/det_math.rs")));
        assert!(reader.exempt("math_bypass", &at("crates/k/src/math.rs")));
        assert!(reader.exempt("math_bypass", &at("crates/k/src/math/cr_atan2f.rs")));
        assert!(reader.exempt("math_bypass", &at("crates/detsim/src/lib.rs")));
        assert!(reader.exempt("direct_libm", &at("crates/k/src/math.rs")));
        assert!(!reader.exempt("direct_libm", &at("crates/k/src/portable.rs")));
    }

    /// Hyphenated package names lower to underscores in rustc `DefId` paths, so `math_bypass`
    /// normalizes the package name before building its prefix.
    #[test]
    fn math_bypass_normalizes_hyphenated_package_names() {
        let dir = regia_test_utils::TempDir::new("det-scan-typed-bypass-hyphen");
        let root: &Path = &dir;
        std::fs::create_dir_all(root.join("crates/phys-core/src")).expect("mkdir");
        std::fs::write(
            root.join("crates/phys-core/Cargo.toml"),
            "[package]\nname = \"phys-core\"\n",
        )
        .expect("write");
        let closure: Closure = toml::from_str(
            "math_module = \"crates/phys-core/src/math.rs\"\n\
             math_provider = \"crates/phys-core/src/det_math.rs\"\n",
        )
        .expect("closure parses");
        let bypass = math_bypass(root, &closure).expect("bypass prefix");
        assert_eq!(bypass.prefix, "phys_core::math::");
        let mut reader = Reader::new(None, Path::new("crates/phys-core/src/math.rs"));
        reader.bypass = Some(bypass);
        assert_eq!(
            reader.bypass_rule("phys_core::math::acos"),
            Some(("math_bypass", "math::".to_owned()))
        );
    }
}
