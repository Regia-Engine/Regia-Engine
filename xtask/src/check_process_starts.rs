// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-process-starts`: shipped code starts programs by full path and never through a
//! script host (ADR-16852, `docs/specs/21-tooling-and-packaging.md` § 10).
//!
//! A bare name handed to the operating system is looked up in places another program can write to
//! (on Windows the current directory comes before `PATH`), and a script host (`sh -c`, `cmd /c`,
//! PowerShell) reads the text it is given as code, so a file name or a project name can become a
//! command. `regia_core::program` resolves a name to the full path of an executable file; the scan
//! finds the starts that do not go through it. Three rules:
//!
//! - `bare-name`: `Command::new` with a literal that is not a full path.
//! - `script-host`: a start, a `regia_core::program` lookup or one of the tool-probe wrappers
//!   (`.probe(`, `.output(`, `::action(`) that names a shell, a script host, or a `.bat` / `.cmd` file.
//! - `script-line`: an argument list that starts a script host with its "run this text" switch
//!   (`["sh", "-c", ..]`, `["cmd", "/c", ..]`).
//!
//! The scan reads the source text of `crates/*/src` without comments and test-only items. A program
//! held in a variable is resolved when the same file binds the name to a literal; other variables
//! are counted in the summary line, not judged.
//!
//! [`ALLOWLIST`] (`docs/ci/process-starts.toml`) lists the crates that never ship and the starts
//! that must stay, each with a reason. A row that matches nothing is stale and fails the check.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;

use crate::det_scan::{blank_source, collect_module_files, rel_path, without_test_items};

/// Workspace-relative path of the allowlist.
pub const ALLOWLIST: &str = "docs/ci/process-starts.toml";

/// Programs that run text as code, without `.exe`.
const SCRIPT_HOSTS: &[&str] = &[
    "sh",
    "bash",
    "dash",
    "zsh",
    "ksh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "wscript",
    "cscript",
    "mshta",
];

/// One start that breaks a rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    /// Workspace-relative path.
    pub path: String,
    /// 1-based line of the program name.
    pub line: usize,
    /// `bare-name`, `script-host` or `script-line`.
    pub rule: &'static str,
    /// The program as written.
    pub program: String,
    /// The source line, trimmed.
    pub text: String,
}

impl std::fmt::Display for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: [{}] `{}`: {}",
            self.path, self.line, self.rule, self.program, self.text
        )
    }
}

/// What the scan found in one file.
#[derive(Debug, Default)]
pub struct FileScan {
    /// Starts that break a rule, by line.
    pub hits: Vec<Hit>,
    /// `Command::new` calls whose program is a variable the file does not bind to a literal.
    pub unjudged: usize,
}

/// `docs/ci/process-starts.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allowlist {
    #[serde(default)]
    dev_crate: Vec<DevCrate>,
    #[serde(default)]
    allow: Vec<Allow>,
}

/// A crate directory that is never part of a shipped program.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DevCrate {
    name: String,
    reason: String,
}

/// One start that stays.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allow {
    path: String,
    rule: String,
    /// A substring of the source line.
    text: String,
    reason: String,
}

/// The result of a scan of the tree.
#[derive(Debug, Default)]
pub struct Report {
    /// Files read.
    pub files: usize,
    /// Starts that break a rule and have no allowlist row.
    pub hits: Vec<Hit>,
    /// Starts an allowlist row covers.
    pub allowed: usize,
    /// Variable-program starts the scan cannot judge.
    pub unjudged: usize,
    /// Allowlist rows that match nothing or give no reason.
    pub problems: Vec<String>,
}

/// Compile a constant pattern.
fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("constant pattern")
}

/// Calls whose argument names the program to start. Group 1 is the call.
static STARTS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(\b(?:program::(?:command|command_at|find_program|find_in|resolve_in|system_program)|find_program|system_program|command_at)|(?:\.probe|\.output|::action))\s*\(",
    )
});

/// A name bound to one string literal; the literal is read from the unblanked text.
static BINDING: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"\b(?:const|static|let)\s+(\w+)\s*(?::[^=;]*)?=\s*""#));

/// `process::Command` under another name.
static ALIAS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bCommand\s+as\s+(\w+)"));

/// A program that is a shell, a script host, or a batch file.
fn is_script_host(program: &str) -> bool {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    if name.ends_with(".bat") || name.ends_with(".cmd") {
        return true;
    }
    SCRIPT_HOSTS.contains(&name.strip_suffix(".exe").unwrap_or(&name))
}

/// The switches that make a script host run the text after them.
fn is_script_switch(argument: &str) -> bool {
    [
        "-c",
        "-lc",
        "/c",
        "/k",
        "-command",
        "-noprofile",
        "-encodedcommand",
        "-file",
    ]
    .iter()
    .any(|s| argument.eq_ignore_ascii_case(s))
}

/// A path the operating system does not search for: `/usr/bin/x`, `C:\x`, `\\server\x`.
fn is_full_path(program: &str) -> bool {
    let b = program.as_bytes();
    program.starts_with('/')
        || program.starts_with("\\\\")
        || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
}

/// A source file as two texts of the same length, one byte per character: the text itself, and the
/// text with comments, literal contents and test-only items blanked.
struct Source {
    chars: Vec<char>,
    code: String,
    line_starts: Vec<usize>,
}

/// One string literal: where its opening quote is and what it holds.
struct Literal {
    at: usize,
    text: String,
}

impl Source {
    fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let code: String = without_test_items(&blank_source(text).0)
            .chars()
            .map(|c| if c.is_ascii() { c } else { '_' })
            .collect();
        let line_starts = std::iter::once(0)
            .chain(
                chars
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| **c == '\n')
                    .map(|(i, _)| i + 1),
            )
            .collect();
        Self {
            chars,
            code,
            line_starts,
        }
    }

    fn line_of(&self, at: usize) -> usize {
        self.line_starts.partition_point(|start| *start <= at)
    }

    fn line_text(&self, line: usize) -> String {
        let from = self.line_starts[line - 1];
        self.chars[from..]
            .iter()
            .take_while(|c| **c != '\n')
            .collect::<String>()
            .trim()
            .to_owned()
    }

    /// The end of the bracketed text that opens at `open`, or the end of the file.
    fn close_of(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for (i, b) in self.code.bytes().enumerate().skip(open) {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        self.code.len()
    }

    /// The string literals between `from` and `to`. Literal contents are blanked in `code`, so the
    /// quotes that are left are the literals' own.
    fn literals(&self, from: usize, to: usize) -> Vec<Literal> {
        let quotes: Vec<usize> = self.code.as_bytes()[from..to]
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'"')
            .map(|(i, _)| from + i)
            .collect();
        quotes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[open, close]| Literal {
                at: *open,
                text: self.chars[open + 1..*close]
                    .iter()
                    .collect::<String>()
                    .replace("\\\\", "\\"),
            })
            .collect()
    }

    /// The end of the first argument that starts at `from` (`to` is the call's closing bracket).
    fn first_argument_end(&self, from: usize, to: usize) -> usize {
        let mut depth = 0usize;
        for (i, b) in self.code.bytes().enumerate().take(to).skip(from) {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => return i,
                _ => {}
            }
        }
        to
    }

    /// The code between `from` and `at`, without white space at its end.
    fn before(&self, from: usize, at: usize) -> &str {
        self.code[from..at].trim_end()
    }
}

/// A literal in a program expression that is not itself the program: an environment variable's
/// name, a component joined to a folder, a message.
fn is_other_argument(before: &str) -> bool {
    [
        "var(",
        "var_os(",
        "env!(",
        ".join(",
        ".push(",
        ".expect(",
        "extension(",
        ".arg(",
        ".context(",
        ".unwrap_or_default(",
        "file_name(",
        "==",
        "!=",
    ]
    .iter()
    .any(|call| before.ends_with(call))
}

/// Scan one file's text. `path` is only used in the hits.
#[must_use]
pub fn scan_source(path: &str, text: &str) -> FileScan {
    let source = Source::new(text);
    let code = source.code.as_str();
    let mut bindings: BTreeMap<&str, String> = BTreeMap::new();
    for found in BINDING.captures_iter(code) {
        let (Some(all), Some(name)) = (found.get(0), found.get(1)) else {
            continue;
        };
        let open = all.end() - 1;
        let close = code[open + 1..]
            .find('"')
            .map_or(code.len(), |n| open + 1 + n + 1);
        if let Some(value) = source.literals(open, close).pop() {
            bindings.insert(name.as_str(), value.text);
        }
    }
    let mut scan = FileScan::default();
    let mut seen: BTreeSet<(usize, &'static str)> = BTreeSet::new();
    let mut hit = |hits: &mut Vec<Hit>, at: usize, rule: &'static str, program: &str| {
        let line = source.line_of(at);
        if seen.insert((line, rule)) {
            hits.push(Hit {
                path: path.to_owned(),
                line,
                rule,
                program: program.to_owned(),
                text: source.line_text(line),
            });
        }
    };

    // `clap::Command` has the same name; a file that imports it has no process start of that name.
    let clap = code.contains("use clap::Command;") || code.contains("clap::{Command");
    let mut names: Vec<&str> = if clap { Vec::new() } else { vec!["Command"] };
    names.extend(
        ALIAS
            .captures_iter(code)
            .filter_map(|c| c.get(1).map(|m| m.as_str())),
    );
    names.push("process::Command");
    let direct = pattern(&format!(r"\b(?:{})::new\s*\(", names.join("|")));
    for call in direct.find_iter(code) {
        if code[..call.start()].ends_with("clap::") {
            continue;
        }
        let open = call.end() - 1;
        let close = source.close_of(open);
        let argument = &code[open + 1..close];
        // A name that goes through the resolver is a full path by then.
        let resolved = argument.contains("program::") || argument.contains("system_program(");
        let mut judged = resolved;
        for literal in source.literals(open + 1, close) {
            if is_other_argument(source.before(open + 1, literal.at)) {
                continue;
            }
            judged = true;
            if is_script_host(&literal.text) {
                hit(&mut scan.hits, literal.at, "script-host", &literal.text);
            } else if !resolved && !is_full_path(&literal.text) {
                hit(&mut scan.hits, literal.at, "bare-name", &literal.text);
            }
        }
        let name = argument.trim().trim_start_matches('&');
        if let Some(value) = bindings.get(name) {
            judged = true;
            if is_script_host(value) {
                hit(&mut scan.hits, open, "script-host", value);
            } else if !is_full_path(value) {
                hit(&mut scan.hits, open, "bare-name", value);
            }
        }
        if !judged {
            scan.unjudged += 1;
        }
    }

    for call in STARTS.find_iter(code) {
        let open = call.end() - 1;
        let end = source.first_argument_end(open + 1, source.close_of(open));
        for literal in source.literals(open + 1, end) {
            if is_script_host(&literal.text) {
                hit(&mut scan.hits, literal.at, "script-host", &literal.text);
            }
        }
        let name = code[open + 1..end].trim().trim_start_matches('&');
        if let Some(value) = bindings.get(name).filter(|v| is_script_host(v)) {
            hit(&mut scan.hits, open, "script-host", value);
        }
    }

    // Two literals side by side in a list: the host and its switch.
    let literals = source.literals(0, code.len());
    for pair in literals.windows(2) {
        let [host, switch] = pair else { continue };
        let between = &code[host.at + 1..switch.at];
        let Some(between) = between.split_once('"').map(|(_, rest)| rest.trim()) else {
            continue;
        };
        let list = between == "," || between.starts_with('.') && between.ends_with("(),");
        if list && is_script_host(&host.text) && is_script_switch(&switch.text) {
            hit(&mut scan.hits, host.at, "script-line", &host.text);
        }
    }
    scan.hits.sort();
    scan
}

/// Whether a file only holds tests: by name, or by an inner `#![cfg(test)]`.
fn is_test_file(rel: &str, text: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name == "tests.rs"
        || name.ends_with("_tests.rs")
        || rel.contains("/tests/")
        || text.lines().any(|l| l.trim() == "#![cfg(test)]")
}

/// Whether the condition `cfg` holds in test builds only: `test`, or `all(..)` with `test` itself as one of its
/// arguments. `all(unix, any(x, test))` and `all(unix, not(test))` also hold in shipped builds.
fn needs_test(cfg: &str) -> bool {
    let Some(arguments) = cfg.strip_prefix("all(").and_then(|c| c.strip_suffix(')')) else {
        return cfg == "test";
    };
    let mut depth = 0_u32;
    arguments
        .split(|c| {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            c == ',' && depth == 0
        })
        .any(|argument| argument.trim() == "test")
}

/// Files a `#[cfg(test)]` or `#[cfg(all(.., test))]` module declaration with a `#[path]` names, and
/// modules gated by `test` in second place, which the module walk does not know.
fn gated_modules(rel: &str, text: &str) -> Vec<String> {
    static GATED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r#"(?m)^\s*#\[cfg\((test|all\([^\]]*\))\)\]\s*(?:#\[path\s*=\s*"([^"]+)"\]\s*)?(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;"#,
        )
    });
    let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
    let stem = rel
        .rsplit('/')
        .next()
        .and_then(|n| n.strip_suffix(".rs"))
        .unwrap_or_default();
    GATED
        .captures_iter(text)
        .filter(|c| c.get(1).is_some_and(|cfg| needs_test(cfg.as_str())))
        .flat_map(|c| match (c.get(2), c.get(3)) {
            (Some(path), _) => vec![format!("{dir}/{}", path.as_str())],
            (None, Some(name)) if matches!(stem, "mod" | "lib" | "main") => {
                vec![format!("{dir}/{}.rs", name.as_str())]
            }
            (None, Some(name)) => vec![format!("{dir}/{stem}/{}.rs", name.as_str())],
            (None, None) => Vec::new(),
        })
        .collect()
}

/// Scan `crates/*/src` under `root` against the allowlist.
pub fn scan(root: &Path) -> Result<Report> {
    let allow_path = root.join(ALLOWLIST);
    let allow: Allowlist = match std::fs::read_to_string(&allow_path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {ALLOWLIST}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Allowlist::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {ALLOWLIST}")),
    };
    let mut report = Report::default();
    let crates = root.join("crates");
    let mut dirs: Vec<_> = std::fs::read_dir(&crates)
        .with_context(|| format!("reading {}", crates.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("src").is_dir())
        .collect();
    dirs.sort();
    for dev in &allow.dev_crate {
        if !dirs
            .iter()
            .any(|d| d.file_name().is_some_and(|n| n == dev.name.as_str()))
        {
            report
                .problems
                .push(format!("dev_crate `{}` is not a folder of crates/", dev.name));
        }
        if dev.reason.trim().is_empty() {
            report
                .problems
                .push(format!("dev_crate `{}` gives no reason", dev.name));
        }
    }
    let mut files = Vec::new();
    for dir in dirs {
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        if !allow.dev_crate.iter().any(|d| Some(&d.name) == name.as_ref()) {
            collect_module_files(&dir.join("src"), &mut files);
        }
    }
    let mut texts = Vec::new();
    let mut gated: BTreeSet<String> = BTreeSet::new();
    for file in files {
        let rel = rel_path(root, &file);
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {rel}"))?;
        if !is_test_file(&rel, &text) {
            gated.extend(gated_modules(&rel, &text));
            texts.push((rel, text));
        }
    }
    let mut used = vec![false; allow.allow.len()];
    for (rel, text) in texts.iter().filter(|(rel, _)| !gated.contains(rel)) {
        report.files += 1;
        let found = scan_source(rel, text);
        report.unjudged += found.unjudged;
        for hit in found.hits {
            let row = allow
                .allow
                .iter()
                .position(|a| a.path == hit.path && a.rule == hit.rule && hit.text.contains(&a.text));
            match row {
                Some(i) => {
                    used[i] = true;
                    report.allowed += 1;
                }
                None => report.hits.push(hit),
            }
        }
    }
    for (row, used) in allow.allow.iter().zip(used) {
        if row.reason.trim().is_empty() || row.text.trim().is_empty() {
            report.problems.push(format!(
                "the row for {} `{}` needs a text and a reason",
                row.path, row.text
            ));
        }
        if !used {
            report.problems.push(format!(
                "stale row: {} [{}] `{}` matches no process start",
                row.path, row.rule, row.text
            ));
        }
    }
    Ok(report)
}

/// Run the check: print every hit and every allowlist problem; exit 1 when there is one.
pub fn run(root: &Path) -> Result<ExitCode> {
    let report = scan(root)?;
    for hit in &report.hits {
        println!("{hit}");
    }
    for problem in &report.problems {
        println!("{ALLOWLIST}: {problem}");
    }
    let counts = format!(
        "{} files, {} allowlisted, {} starts of a variable program not judged",
        report.files, report.allowed, report.unjudged
    );
    if report.hits.is_empty() && report.problems.is_empty() {
        println!("check-process-starts: ok ({counts})");
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "check-process-starts: {} start(s) and {} allowlist problem(s) ({counts}); start programs through \
         `regia_core::program` with their arguments as a list, or add a row with a reason to {ALLOWLIST}",
        report.hits.len(),
        report.problems.len()
    );
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::unique_temp_dir;

    fn rules(text: &str) -> Vec<(&'static str, String)> {
        scan_source("crates/regia_x/src/lib.rs", text)
            .hits
            .into_iter()
            .map(|h| (h.rule, h.program))
            .collect()
    }

    #[test]
    fn a_shell_and_a_bare_name_are_hits() {
        assert_eq!(
            rules(r#"fn f() { std::process::Command::new("sh").arg("-c"); }"#),
            [("script-host", "sh".to_owned())]
        );
        assert_eq!(
            rules(r#"fn f() { Command::new("git").arg("status"); }"#),
            [("bare-name", "git".to_owned())]
        );
        assert_eq!(
            rules("use std::process::Command as Os;\nfn f() { Os::new(\n    \"git\",\n); }"),
            [("bare-name", "git".to_owned())]
        );
        assert_eq!(
            rules("const TOOL: &str = \"git\";\nfn f() { Command::new(TOOL); }"),
            [("bare-name", "git".to_owned())]
        );
        assert_eq!(
            rules(r#"fn f() { Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())); }"#),
            [("bare-name", "cargo".to_owned())]
        );
    }

    #[test]
    fn a_script_host_is_a_hit_however_it_is_named() {
        for text in [
            r#"fn f() { Command::new("/bin/sh"); }"#,
            r#"fn f() { Command::new("C:\\Windows\\System32\\cmd.exe"); }"#,
            r#"fn f() { regia_core::program::command("bash"); }"#,
            r#"fn f() { let p = system_program("WindowsPowerShell/v1.0/powershell.exe"); }"#,
            r#"fn f() { program::command_at("run.bat"); }"#,
            r#"fn f(h: &Host) { h.probe("powershell", &["-NoProfile"]); }"#,
        ] {
            let found = rules(text);
            assert_eq!(found.len(), 1, "{text}: {found:?}");
            assert_eq!(found[0].0, "script-host", "{text}");
        }
        assert_eq!(
            rules(r#"fn f() -> Vec<String> { vec!["cmd".into(), "/c".into(), "start".into()] }"#),
            [("script-line", "cmd".to_owned())]
        );
    }

    #[test]
    fn full_paths_resolved_names_comments_and_tests_pass() {
        let text = r#"
// Command::new("sh") would be a shell.
fn f() {
    Command::new("/usr/bin/git");
    program::command("git").arg("sh");
    Command::new(program::system_program("tar.exe"));
    Command::new(root.join("bin").join("tool"));
    let shown = "Command::new(\"sh\")";
    child.output();
}
#[cfg(test)]
mod tests {
    fn g() { Command::new("sh"); }
}
"#;
        assert!(rules(text).is_empty(), "{:?}", rules(text));
        assert!(rules(r#"use clap::Command; fn f() { Command::new("regia"); }"#).is_empty());
    }

    #[test]
    fn a_variable_program_is_counted() {
        let scan = scan_source("x.rs", "fn f(p: &Path) { Command::new(p); }");
        assert_eq!((scan.hits.len(), scan.unjudged), (0, 1));
    }

    #[test]
    fn a_module_that_ships_is_not_taken_for_a_test_module() {
        let files = |cfg: &str| gated_modules("a/linux.rs", &format!("#[cfg({cfg})]\nmod portal;\n"));
        for shipped in [
            "all(target_os = \"linux\", any(has_window, test))",
            "all(not(test), unix)",
            "all(unix, feature = \"test\")",
        ] {
            assert!(files(shipped).is_empty(), "{shipped}");
        }
        for tests in ["test", "all(windows, test)", "all(test, any(unix, windows))"] {
            assert_eq!(files(tests), ["a/linux/portal.rs"], "{tests}");
        }
    }

    #[test]
    fn a_tree_fails_until_its_starts_have_a_row_with_a_reason() {
        let dir = unique_temp_dir("process-starts");
        let src = dir.join("crates/regia_x/src");
        std::fs::create_dir_all(&src).expect("source folder");
        std::fs::create_dir_all(dir.join("docs/ci")).expect("docs folder");
        std::fs::write(
            src.join("lib.rs"),
            "#[cfg(all(windows, test))]\nmod only_tests;\nfn f() { Command::new(\"sh\"); }\nfn g() { Command::new(\"git\"); }\n",
        )
        .expect("source");
        std::fs::write(
            src.join("only_tests.rs"),
            "fn f() { Command::new(\"icacls\"); }\n",
        )
        .expect("source");
        let report = scan(&dir).expect("scan");
        let found: Vec<_> = report.hits.iter().map(|h| (h.line, h.rule)).collect();
        assert_eq!(found, [(3, "script-host"), (4, "bare-name")]);
        assert_eq!(run(&dir).expect("run"), ExitCode::FAILURE);

        let row = |rule: &str, text: &str, reason: &str| {
            format!(
                "[[allow]]\npath = \"crates/regia_x/src/lib.rs\"\nrule = \"{rule}\"\ntext = '{text}'\nreason = \"{reason}\"\n"
            )
        };
        let list = dir.join(ALLOWLIST);
        let both =
            row("script-host", "new(\"sh\")", "a reason") + &row("bare-name", "new(\"git\")", "a reason");
        std::fs::write(&list, &both).expect("allowlist");
        assert_eq!(run(&dir).expect("run"), ExitCode::SUCCESS);

        // A row without a reason, and a row whose start is gone, fail.
        std::fs::write(
            &list,
            row("script-host", "new(\"sh\")", "") + &row("bare-name", "new(\"git\")", "a reason"),
        )
        .expect("allowlist");
        assert_eq!(scan(&dir).expect("scan").problems.len(), 1);
        std::fs::write(&list, both + &row("bare-name", "new(\"curl\")", "a reason")).expect("allowlist");
        assert_eq!(scan(&dir).expect("scan").problems.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_shipped_crates_pass() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let report = scan(&root).expect("scan");
        assert!(report.files > 100, "the scan read {} files", report.files);
        assert!(
            report.hits.is_empty() && report.problems.is_empty(),
            "{:#?}\n{:#?}",
            report.hits,
            report.problems
        );
    }
}
