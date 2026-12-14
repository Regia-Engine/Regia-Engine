// SPDX-License-Identifier: MPL-2.0
//! KI-GP-002 (ADR-11128): the typed pass of `det-scan` lints the typed tree, not the text.
//!
//! Each fixture is a throwaway workspace with one crate on its lockstep closure. The tests first
//! run the lexical pre-pass and assert it is clean: that is the gap this change closes (the text scan
//! cannot see a receiver's type, a token a macro wrote, or a file a `#[path]` attribute, an
//! `include!` or a build script pulls in). They then run the typed pass on the same report and
//! assert it names the line. No wall clock and no fixed temp path: every fixture is a
//! `regia_test_utils::TempDir`, and its files are written atomically.

use std::path::Path;

use xtask::det_scan::{Closure, Report, scan_closure, scan_typed};

/// `(file, line, rule, what)` of a report's findings, in report order.
type Found = Vec<(String, usize, &'static str, String)>;

fn found(report: &Report) -> Found {
    report
        .findings
        .iter()
        .map(|f| (f.file.clone(), f.line, f.rule, f.what.clone()))
        .collect()
}

/// A throwaway workspace whose lockstep closure lists the one crate `crates/sim`. It carries the
/// repository's pinned `rust-toolchain.toml` channel, so the typed tree comes from the compiler the
/// repository builds with.
struct Fixture {
    dir: regia_test_utils::TempDir,
    /// The workspace also holds `crates/util`, a crate outside the closure (an `[[exempt]]` row).
    util: bool,
}

impl Fixture {
    /// A workspace with `lib.rs` as the crate's library source.
    fn new(tag: &str, lib: &str) -> Self {
        Self::with_util(tag, lib, "")
    }

    /// The same workspace with a second crate `util` (not on the closure) whose library is `util`.
    fn with_util(tag: &str, lib: &str, util: &str) -> Self {
        let fx = Self {
            dir: regia_test_utils::TempDir::new(tag),
            util: !util.is_empty(),
        };
        let members = if fx.util {
            "\"crates/sim\", \"crates/util\""
        } else {
            "\"crates/sim\""
        };
        fx.write("Cargo.toml", &format!("[workspace]\nmembers = [{members}]\n"));
        let pinned =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../rust-toolchain.toml"))
                .expect("the repository pins its toolchain");
        let channel = pinned
            .lines()
            .find_map(|line| line.strip_prefix("channel = "))
            .expect("a `channel = \"...\"` line");
        fx.write(
            "rust-toolchain.toml",
            &format!("[toolchain]\nchannel = {channel}\n"),
        );
        let dependency = if fx.util {
            "\n[dependencies]\nutil = { path = \"../util\" }\n"
        } else {
            ""
        };
        fx.write(
            "crates/sim/Cargo.toml",
            &format!("[package]\nname = \"sim\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{dependency}"),
        );
        if fx.util {
            fx.write(
                "crates/util/Cargo.toml",
                "[package]\nname = \"util\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
            );
            fx.write("crates/util/src/lib.rs", util);
        }
        // A closure crate carries the lockstep clippy config; without it the lexical pass reports a
        // closure problem before the typed pass runs.
        let clippy = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/regia_detsim/clippy.toml"),
        )
        .expect("the repository's lockstep clippy.toml");
        fx.write("crates/sim/clippy.toml", &clippy);
        fx.write("crates/sim/src/lib.rs", lib);
        fx
    }

    /// Writes `text` to the workspace-relative `rel`, creating its parents, through a temp file and
    /// a rename.
    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the fixture directory");
        }
        regia_test_utils::write_atomic(&path, text.as_bytes()).expect("write the fixture file");
    }

    fn closure(&self) -> Closure {
        let exempt = if self.util {
            "[[exempt]]\nname = \"util\"\nwhy = \"host-side aliases for the fixture\"\n"
        } else {
            ""
        };
        toml::from_str(&format!(
            "math_module = \"crates/sim/src/math.rs\"\n\
             [[crate]]\npath = \"crates/sim\"\nwhy = \"fixture\"\n{exempt}"
        ))
        .expect("the fixture closure parses")
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }
}

/// The lexical pre-pass over the fixture, with no closure problem.
fn lexical(fx: &Fixture) -> Report {
    let closure = fx.closure();
    let report = scan_closure(fx.root(), &closure).expect("the lexical pre-pass runs");
    assert!(
        report.problems.is_empty(),
        "closure problems: {:?}",
        report.problems
    );
    report
}

/// The typed pass over a lexical report.
fn typed(fx: &Fixture) -> Report {
    let closure = fx.closure();
    let mut report = lexical(fx);
    scan_typed(fx.root(), &closure, &mut report).expect("the typed pass runs");
    assert!(
        report.problems.is_empty(),
        "closure problems: {:?}",
        report.problems
    );
    report
}

/// The unhinted float `a.max(b)`: the text scan sees `.max(` with no `f32` token or float literal
/// on the line, so it cannot tell the receiver from `usize`. The typed tree names the callee.
#[test]
fn ki_gp_002_float_max_is_flagged() {
    let fx = Fixture::new(
        "det-scan-typed-max",
        "pub fn larger(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    let before = lexical(&fx);
    assert!(
        before.is_clean(),
        "the lexical pre-pass cannot see the receiver's type; it is the gap this lane closes: {:?}",
        before.findings
    );
    assert_eq!(before.typed.targets, 0, "the pre-pass alone lints nothing typed");

    let after = typed(&fx);
    assert_eq!(
        found(&after),
        [(
            "crates/sim/src/lib.rs".to_owned(),
            2,
            "std_float_fn",
            "max".to_owned()
        )],
        "{after:?}"
    );
    assert!(!after.is_clean());
    assert_eq!(after.to_json()["ok"], false);
    assert_eq!(after.typed.targets, 1, "one library target was linted");
    assert!(after.typed.bodies >= 1, "{:?}", after.typed);
    assert_eq!(after.typed.calls, 1, "one function use: the max call");
    assert_eq!(
        after.findings[0].text, "a.max(b)",
        "the finding quotes the source line"
    );
}

/// A `macro_rules!` macro whose body writes the forbidden op: the call site reads `larger!(a, b)`,
/// which matches no rule, and the macro's own line has no float hint. The typed tree is printed
/// after expansion, so the op is flagged where the macro defines it.
#[test]
fn ki_gp_002_macro_expands() {
    let fx = Fixture::new(
        "det-scan-typed-macro",
        "macro_rules! larger {\n    ($a:expr, $b:expr) => {\n        $a.max($b)\n    };\n}\n\
         pub fn step(a: f32, b: f32) -> f32 {\n    larger!(a, b)\n}\n",
    );
    let before = lexical(&fx);
    assert!(
        before.is_clean(),
        "neither the call site nor the macro's line carries a float hint: {:?}",
        before.findings
    );

    let after = typed(&fx);
    assert_eq!(
        found(&after),
        [(
            "crates/sim/src/lib.rs".to_owned(),
            3,
            "std_float_fn",
            "max".to_owned()
        )],
        "the op is flagged on the macro's own line: {after:?}"
    );
    assert_eq!(after.findings[0].text, "$a.max($b)");
}

/// A module a `#[path]` attribute pulls from outside `src/`: the lexical scan collects the `.rs`
/// files under `src/`, so it never reads this file. The compiler does.
#[test]
fn ki_gp_002_generated_module_is_scanned() {
    let fx = Fixture::new(
        "det-scan-typed-path",
        "#[path = \"../generated/rules.rs\"]\nmod rules;\n\n\
         pub fn pick(a: f32, b: f32) -> f32 {\n    rules::pick(a, b)\n}\n",
    );
    fx.write(
        "crates/sim/generated/rules.rs",
        "pub fn pick(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    let before = lexical(&fx);
    assert_eq!(before.files, 1, "only src/lib.rs is read by the pre-pass");
    assert!(before.is_clean(), "{:?}", before.findings);

    let after = typed(&fx);
    assert_eq!(
        found(&after),
        [(
            "crates/sim/generated/rules.rs".to_owned(),
            2,
            "std_float_fn",
            "max".to_owned()
        )],
        "{after:?}"
    );
}

/// Code a build script generates and `include!` pulls in: it is in no source file the lexical scan
/// can read. The typed tree has it, under the build's output directory.
#[test]
fn ki_gp_002_generated_build_output_is_scanned() {
    let fx = Fixture::new(
        "det-scan-typed-out-dir",
        "include!(concat!(env!(\"OUT_DIR\"), \"/table.rs\"));\n\n\
         pub fn from_table(a: f32, b: f32) -> f32 {\n    table_pick(a, b)\n}\n",
    );
    fx.write(
        "crates/sim/build.rs",
        "use std::path::Path;\n\
         fn main() {\n\
             let out = std::env::var_os(\"OUT_DIR\").expect(\"OUT_DIR\");\n\
             let table = Path::new(&out).join(\"table.rs\");\n\
             std::fs::write(&table, \"pub fn table_pick(a: f32, b: f32) -> f32 {\\n    a.max(b)\\n}\\n\")\n\
                 .expect(\"write table\");\n\
             println!(\"cargo:rerun-if-changed=build.rs\");\n\
         }\n",
    );
    let before = lexical(&fx);
    assert!(before.is_clean(), "{:?}", before.findings);

    let after = typed(&fx);
    let found = found(&after);
    assert_eq!(found.len(), 1, "{after:?}");
    let (file, line, rule, what) = &found[0];
    assert!(
        under_build_dir(&fx, file) && file.ends_with("/out/table.rs"),
        "the generated file under the build directory: {file}"
    );
    assert_eq!((*line, *rule, what.as_str()), (2, "std_float_fn", "max"));
    assert_eq!(
        after.findings[0].text, "a.max(b)",
        "the generated source is read wherever the build directory is"
    );
}

/// The fixture's cargo target directory as cargo resolves it (`CARGO_TARGET_DIR`,
/// `build.target-dir` or `<root>/target`).
fn target_dir(fx: &Fixture) -> String {
    let output = std::process::Command::new("cargo")
        .args(["metadata", "--offline", "--no-deps", "--format-version", "1"])
        .current_dir(fx.root())
        .output()
        .expect("run cargo metadata");
    assert!(output.status.success(), "cargo metadata on the fixture");
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON");
    metadata["target_directory"]
        .as_str()
        .expect("a target_directory")
        .to_owned()
}

/// A reported file is under the build directory: `target/...` relative to the root, or absolute
/// under a target directory outside it.
fn under_build_dir(fx: &Fixture, file: &str) -> bool {
    if file.starts_with("target/") {
        return true;
    }
    let dir = Path::new(&target_dir(fx)).to_path_buf();
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
    Path::new(file).starts_with(&dir) || Path::new(file).starts_with(&canonical)
}

/// Build output under a target directory outside the workspace (`build.target-dir`, as the merge
/// gate's `CARGO_TARGET_DIR` does): the file is reported by its absolute path, and a waiver in the
/// generated source still applies, so only the unwaived line is a finding.
#[test]
fn ki_gp_002_generated_output_in_an_outside_target_dir_reads_its_waiver() {
    let fx = Fixture::new(
        "det-scan-typed-outside-target",
        "include!(concat!(env!(\"OUT_DIR\"), \"/table.rs\"));\n\n\
         pub fn from_table(a: f32, b: f32) -> f32 {\n    table_pick(a, b) + table_raw(a, b)\n}\n",
    );
    // A version of its own: under a shared `CARGO_TARGET_DIR` cargo names a path crate's build
    // directory from its name, version and workspace-relative path, so another `sim 0.0.0` fixture
    // with a build script would share (and overwrite) this one's `OUT_DIR`.
    fx.write(
        "crates/sim/Cargo.toml",
        "[package]\nname = \"sim\"\nversion = \"0.0.1\"\nedition = \"2021\"\n",
    );
    let outside = regia_test_utils::TempDir::new("det-scan-typed-outside-target-dir");
    let outside_path = outside.path().to_str().expect("a UTF-8 temp path");
    fx.write(
        ".cargo/config.toml",
        &format!(
            "[build]\ntarget-dir = {}\n",
            toml::Value::String(outside_path.to_owned())
        ),
    );
    fx.write(
        "crates/sim/table.in",
        "pub fn table_pick(a: f32, b: f32) -> f32 {\n\
         \x20   // det-scan: allow(std_float_fn): fixture: a reviewed float max in generated code\n\
         \x20   a.max(b)\n\
         }\n\
         pub fn table_raw(a: f32, b: f32) -> f32 {\n\
         \x20   a.max(b)\n\
         }\n",
    );
    fx.write(
        "crates/sim/build.rs",
        "fn main() {\n\
             let out = std::env::var_os(\"OUT_DIR\").expect(\"OUT_DIR\");\n\
             std::fs::copy(\"table.in\", std::path::Path::new(&out).join(\"table.rs\"))\n\
                 .expect(\"copy table\");\n\
             println!(\"cargo:rerun-if-changed=table.in\");\n\
         }\n",
    );
    let target = target_dir(&fx);
    assert!(
        !Path::new(&target).starts_with(fx.root()),
        "the fixture builds outside its root: {target}"
    );
    let before = lexical(&fx);
    assert!(before.is_clean(), "{:?}", before.findings);

    let after = typed(&fx);
    let found = found(&after);
    assert_eq!(found.len(), 1, "only the unwaived line: {after:?}");
    let (file, line, rule, what) = &found[0];
    assert!(
        Path::new(file).is_absolute() && under_build_dir(&fx, file) && file.ends_with("/out/table.rs"),
        "the generated file keeps its absolute name under the outside target directory: {file}"
    );
    assert_eq!((*line, *rule, what.as_str()), (6, "std_float_fn", "max"));
    assert_eq!(after.findings[0].text, "a.max(b)");
}

/// The typed pass does not guess: integer `min`/`max`/`clamp`, `Iterator::max`, the allowed float
/// methods, a local `det_max` and an `Ord` bound are clean. Nothing here is flagged that the rules
/// do not name.
#[test]
fn ki_gp_002_typed_pass_leaves_integer_and_iterator_extrema_clean() {
    let fx = Fixture::new(
        "det-scan-typed-clean",
        "use std::collections::BTreeMap;\n\
         pub fn count_max(a: usize, b: usize) -> usize {\n    a.max(b)\n}\n\
         pub fn clamp_count(c: u32) -> u32 {\n    c.clamp(2, 40)\n}\n\
         pub fn smallest(a: i64, b: i64) -> i64 {\n    a.min(b)\n}\n\
         pub fn biggest(xs: &[u32]) -> Option<u32> {\n    xs.iter().copied().max()\n}\n\
         pub fn nearest(xs: &[f32], to: f32) -> Option<f32> {\n    xs.iter().copied().min_by(|a, b| (a - to).abs().total_cmp(&(b - to).abs()))\n}\n\
         pub fn ordered<T: Ord>(a: T, b: T) -> T {\n    a.max(b)\n}\n\
         pub fn det_max(a: f32, b: f32) -> f32 {\n    if a.is_nan() || a < b { b } else { a }\n}\n\
         pub fn plain(a: f32, b: f32, n: i32) -> f32 {\n\
             let m = det_max(a, b);\n\
             let _ = f32::MAX;\n\
             let _ = f32::from_bits(1);\n\
             let _ = a.abs() + a.signum() + a.floor() + a.ceil() + a.round() + a.trunc() + a.fract();\n\
             let _ = a.rem_euclid(b) + a.div_euclid(b);\n\
             let _ = core::cmp::max(1_u32, 2);\n\
             let _ = n.pow(3);\n\
             let _ = a < b;\n\
             let _ = a == b;\n\
             let _ = a.total_cmp(&b);\n\
             m\n\
         }\n\
         pub fn sum(m: &BTreeMap<u32, f32>) -> f32 {\n    m.values().sum()\n}\n",
    );
    let after = typed(&fx);
    assert!(
        after.is_clean(),
        "integer, iterator and allowed float code is clean: {:?} {:?}",
        after.findings,
        after.problems
    );
    assert!(
        after.typed.calls >= 15,
        "the pass did read the bodies: {:?}",
        after.typed
    );
}

/// A typed finding takes the same reasoned waiver as a lexical one: on its line or the line above,
/// with the rule and a reason. A waiver without a reason is a finding of its own.
#[test]
fn ki_gp_002_typed_finding_takes_a_reasoned_allow() {
    let above = Fixture::new(
        "det-scan-typed-allow-above",
        "pub fn preview(a: f32, b: f32) -> f32 {\n\
         // det-scan: allow(std_float_fn): host-only preview, never stepped by the sim\n\
         a.max(b)\n}\n",
    );
    assert!(typed(&above).is_clean(), "a waiver on the line above");

    let same_line = Fixture::new(
        "det-scan-typed-allow-line",
        "pub fn preview(a: f32, b: f32) -> f32 {\n    a.max(b) // det-scan: allow(std_float_fn): host-only preview\n}\n",
    );
    assert!(typed(&same_line).is_clean(), "a waiver on the line");

    let no_reason = Fixture::new(
        "det-scan-typed-allow-noreason",
        "pub fn preview(a: f32, b: f32) -> f32 {\n\
         // det-scan: allow(std_float_fn)\n\
         a.max(b)\n}\n",
    );
    let after = typed(&no_reason);
    assert_eq!(
        found(&after).iter().map(|f| (f.1, f.2)).collect::<Vec<_>>(),
        [(3, "allow_without_reason"), (3, "std_float_fn")],
        "{after:?}"
    );

    let other_rule = Fixture::new(
        "det-scan-typed-allow-other",
        "// det-scan: allow(wall_clock): not this one\n pub fn preview(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
    );
    assert_eq!(
        found(&typed(&other_rule)).iter().map(|f| f.2).collect::<Vec<_>>(),
        ["std_float_fn"]
    );

    let in_macro = Fixture::new(
        "det-scan-typed-allow-macro",
        "macro_rules! larger {\n    ($a:expr, $b:expr) => { $a.max($b) }; // det-scan: allow(std_float_fn): host-only preview\n}\n\
         pub fn step(a: f32, b: f32) -> f32 {\n    larger!(a, b)\n}\n",
    );
    assert!(
        typed(&in_macro).is_clean(),
        "the waiver goes where the macro writes the op"
    );
}

/// A closure crate that does not compile is a closure problem with the compiler's message, never a
/// panic and never a silent pass.
#[test]
fn ki_gp_002_typed_pass_reports_a_broken_crate_as_a_problem() {
    let fx = Fixture::new(
        "det-scan-typed-broken",
        "pub fn broken(a: f32) -> f32 {\n    a.max()\n}\n",
    );
    let closure = fx.closure();
    let mut report = lexical(&fx);
    assert!(report.is_clean(), "{:?}", report.findings);
    scan_typed(fx.root(), &closure, &mut report).expect("the typed pass reports, it does not fail");
    assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    let problem = &report.problems[0];
    assert!(
        problem.contains("crates/sim") && problem.contains("typed"),
        "{problem}"
    );
    assert!(!report.is_clean());
    assert_eq!(report.to_json()["ok"], false);
}

/// The host rules reach through a dependency: `util` re-exports `Instant` as `Clock` and names a
/// `HashMap` as `Bag`, and neither name is in the lockstep crate's text. The typed tree names the
/// definition, and the operand's type of a cast the text cannot see either.
#[test]
fn ki_gp_002_typed_pass_sees_host_rules_through_aliases() {
    let fx = Fixture::with_util(
        "det-scan-typed-aliases",
        "pub fn when() -> std::time::Duration {\n    let t = util::Clock::now();\n    t.elapsed()\n}\n\
         pub fn total(b: &util::Bag) -> f32 {\n    b.values().sum()\n}\n\
         pub fn key() -> Option<String> {\n    std::env::var(\"KEY\").ok()\n}\n\
         pub fn address(xs: &[f32]) -> usize {\n    let p = xs.as_ptr();\n    p as usize\n}\n",
        "pub use std::time::Instant as Clock;\npub type Bag = std::collections::HashMap<u32, f32>;\n",
    );
    let before = found(&lexical(&fx));
    assert_eq!(
        before.iter().map(|f| (f.1, f.2)).collect::<Vec<_>>(),
        [(9, "env_read")],
        "the pre-pass sees the plain `env::var` and none of the aliased ones: {before:?}"
    );

    let after = typed(&fx);
    let mut by_line: Vec<(usize, &'static str)> = found(&after).iter().map(|f| (f.1, f.2)).collect();
    by_line.sort();
    assert_eq!(
        by_line,
        [
            (2, "wall_clock"),
            (6, "hash_iteration"),
            (9, "env_read"),
            (13, "address_order"),
        ],
        "{after:?}"
    );
}

/// A hash container the text pass judges (it is named, with a waiver) still has its iteration judged
/// per line: the waiver on the mention covers the mention, and `by_id.values()` two lines down is a
/// finding of its own unless that line carries its own waiver. A lookup (`get`) on the waived
/// container is not iteration and stays clean.
#[test]
fn ki_gp_002_typed_type_rules_judge_iteration_per_line() {
    let fx = Fixture::new(
        "det-scan-typed-type-rule",
        "pub fn total(\n\
         // det-scan: allow(hash_iteration): lookup by id only\n\
         by_id: &std::collections::HashMap<u32, f32>,\n\
         ) -> f32 {\n    by_id.values().sum()\n}\n\
         pub fn lookup(\n\
         // det-scan: allow(hash_iteration): lookup by id only\n\
         by_id: &std::collections::HashMap<u32, f32>,\n\
         ) -> f32 {\n    by_id.get(&3).copied().unwrap_or(0.0)\n}\n\
         pub fn walk(\n\
         // det-scan: allow(hash_iteration): lookup by id only\n\
         by_id: &std::collections::HashMap<u32, f32>,\n\
         ) -> f32 {\n    let mut sum = 0.0;\n    for (_, v) in by_id {\n        sum += v;\n    }\n    sum\n}\n",
    );
    assert!(lexical(&fx).is_clean(), "every mention is waived");
    let after = typed(&fx);
    assert_eq!(
        found(&after).iter().map(|f| (f.1, f.2)).collect::<Vec<_>>(),
        [(5, "hash_iteration"), (18, "hash_iteration")],
        "the `values()` call and the `for` loop iterate the container: {:?}",
        after.findings
    );
    assert!(
        after.typed.calls >= 2,
        "the pass did read the body: {:?}",
        after.typed
    );

    let waived = Fixture::new(
        "det-scan-typed-type-rule-waived",
        "pub fn total(\n\
         // det-scan: allow(hash_iteration): lookup by id only\n\
         by_id: &std::collections::HashMap<u32, f32>,\n\
         ) -> f32 {\n\
         // det-scan: allow(hash_iteration): a float sum of an unordered set, host-side readout only\n\
         by_id.values().sum()\n}\n",
    );
    assert!(
        typed(&waived).is_clean(),
        "a waiver on the iterating line covers it"
    );
}

/// The typed `float_sort` rule covers a `Vec` sort the text pass cannot read: the `sort_by` call is
/// in a module a `#[path]` attribute pulls from outside `src/`.
#[test]
fn ki_gp_002_vec_sort_by_partial_cmp_is_flagged() {
    let fx = Fixture::new(
        "det-scan-typed-vec-sort",
        "#[path = \"../generated/rank.rs\"]\nmod rank;\n\n\
         pub fn ranked(xs: Vec<f32>) -> Vec<f32> {\n    rank::rank(xs)\n}\n",
    );
    fx.write(
        "crates/sim/generated/rank.rs",
        "pub fn rank(mut xs: Vec<f32>) -> Vec<f32> {\n    \
         xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal));\n    xs\n}\n",
    );
    assert!(lexical(&fx).is_clean(), "the pre-pass does not read generated/");
    let after = typed(&fx);
    assert_eq!(
        found(&after)
            .iter()
            .map(|f| (f.0.as_str(), f.1, f.2))
            .collect::<Vec<_>>(),
        [("crates/sim/generated/rank.rs", 2, "float_sort")],
        "{after:?}"
    );
}

/// The typed pass is clean on the repository's own lockstep closure: every crate and module, every
/// target it lists (this is the statement the release notes make: a clean scan is a check of the
/// typed tree).
#[test]
fn ki_gp_002_typed_pass_is_clean_on_the_lockstep_closure() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf();
    let closure: Closure = toml::from_str(
        &std::fs::read_to_string(root.join(xtask::det_scan::CLOSURE)).expect("read the lockstep closure"),
    )
    .expect("the closure parses");
    let mut report = scan_closure(&root, &closure).expect("the lexical pre-pass runs");
    assert!(
        report.is_clean(),
        "lexical findings {:?} problems {:?}",
        report.findings,
        report.problems
    );
    scan_typed(&root, &closure, &mut report).expect("the typed pass runs");
    assert!(
        report.problems.is_empty(),
        "typed problems: {:#?}",
        report.problems
    );
    assert!(
        report.findings.is_empty(),
        "typed findings: {:#?}",
        report.findings
    );
    assert!(report.is_clean());
    let typed = &report.to_json()["typed"];
    assert!(
        typed["targets"].as_u64().unwrap_or(0) >= 9,
        "four closure crates and three module crates, with the binaries: {typed}"
    );
    assert!(
        typed["bodies"].as_u64().unwrap_or(0) >= 1_000,
        "the closure has thousands of bodies: {typed}"
    );
}

/// The implicit src/main.rs target is part of a closure crate alongside its library.
#[test]
fn typed_pass_scans_the_implicit_main_target() {
    let fx = Fixture::new("det-scan-typed-main", "pub fn harmless() {}\n");
    fx.write(
        "crates/sim/src/main.rs",
        "fn larger(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\nfn main() { let _ = larger(1.0, 2.0); }\n",
    );
    assert!(lexical(&fx).is_clean());
    let after = typed(&fx);
    assert_eq!(after.typed.targets, 2, "the library and the implicit binary");
    assert_eq!(
        found(&after),
        [(
            "crates/sim/src/main.rs".to_owned(),
            2,
            "std_float_fn",
            "max".to_owned()
        )]
    );
}

/// Listing two modules of one package must lint both, without linting host-only siblings.
#[test]
fn typed_pass_keeps_every_module_row_in_one_package() {
    let fx = Fixture::new(
        "det-scan-typed-two-modules",
        "mod first;\nmod second;\nmod host;\n",
    );
    for module in ["first", "second", "host"] {
        fx.write(
            &format!("crates/sim/src/{module}.rs"),
            "pub fn larger(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\n",
        );
    }
    let closure: Closure = toml::from_str(
        "math_module = \"crates/sim/src/math.rs\"\n\
         [[module]]\npath = \"crates/sim/src/first.rs\"\nwhy = \"first sim module\"\n\
         [[module]]\npath = \"crates/sim/src/second.rs\"\nwhy = \"second sim module\"\n",
    )
    .expect("module closure");
    let mut report = scan_closure(fx.root(), &closure).expect("lexical scan");
    assert!(report.is_clean(), "{report:?}");
    scan_typed(fx.root(), &closure, &mut report).expect("typed scan");
    assert!(report.problems.is_empty(), "{report:?}");
    let mut files: Vec<_> = found(&report).into_iter().map(|f| f.0).collect();
    files.sort();
    assert_eq!(files, ["crates/sim/src/first.rs", "crates/sim/src/second.rs"]);
}

/// Cargo's named target and default feature graph determine which binaries are compiled.
#[test]
fn typed_pass_respects_default_and_disabled_binary_features() {
    let fx = Fixture::new("det-scan-typed-bin-features", "pub fn harmless() {}\n");
    fx.write(
        "crates/sim/Cargo.toml",
        "[package]\nname = \"sim\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
         [features]\ndefault = [\"outer\"]\nouter = [\"enabled\"]\nenabled = []\nhost = []\n\
         [[bin]]\nname = \"step\"\npath = \"src/main.rs\"\nrequired-features = [\"enabled\"]\n\
         [[bin]]\nname = \"host\"\nrequired-features = [\"host\"]\n",
    );
    let code =
        "fn larger(a: f32, b: f32) -> f32 {\n    a.max(b)\n}\nfn main() { let _ = larger(1.0, 2.0); }\n";
    fx.write("crates/sim/src/main.rs", code);
    fx.write("crates/sim/src/bin/host.rs", code);
    assert!(lexical(&fx).is_clean());
    let after = typed(&fx);
    assert_eq!(
        after.typed.targets, 2,
        "library plus the default-enabled renamed binary"
    );
    assert_eq!(
        found(&after),
        [(
            "crates/sim/src/main.rs".to_owned(),
            2,
            "std_float_fn",
            "max".to_owned()
        )]
    );
}

/// ADR-14219: an aliased import of the math module (`use crate::math as m; m::acos(x)`) writes
/// no `math::` token, so the lexical pass is clean; the typed pass still flags `math_bypass` in
/// a Strict file (including a hyphenated package name) and exempts the provider file.
#[test]
fn ki_gp_002_math_bypass_through_alias_is_flagged() {
    let fx = Fixture::new(
        "det-scan-typed-math-bypass",
        "pub mod det_math;\npub mod math;\npub mod step;\n",
    );
    fx.write(
        "crates/sim/Cargo.toml",
        "[package]\nname = \"phys-core\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    fx.write(
        "crates/sim/src/math.rs",
        "pub fn acos(x: f32) -> f32 {\n    x * 0.5\n}\n",
    );
    fx.write(
        "crates/sim/src/det_math.rs",
        "use crate::math;\npub fn acos(x: f32) -> f32 {\n    math::acos(x)\n}\n",
    );
    fx.write(
        "crates/sim/src/step.rs",
        "use crate::math as m;\npub fn bad(x: f32) -> f32 {\n    m::acos(x)\n}\n",
    );
    let closure: Closure = toml::from_str(
        "math_module = \"crates/sim/src/math.rs\"\n\
         math_provider = \"crates/sim/src/det_math.rs\"\n\
         [[crate]]\npath = \"crates/sim\"\nwhy = \"fixture\"\n",
    )
    .expect("closure parses");
    let mut report = scan_closure(fx.root(), &closure).expect("lexical scan");
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert!(
        report.is_clean(),
        "aliased call writes no `math::` token, so the lexical pass misses it: {:?}",
        report.findings
    );
    scan_typed(fx.root(), &closure, &mut report).expect("typed scan");
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(
        found(&report),
        [(
            "crates/sim/src/step.rs".to_owned(),
            3,
            "math_bypass",
            "math::".to_owned()
        )],
        "only the Strict file's aliased bypass is flagged: {report:?}"
    );
}
