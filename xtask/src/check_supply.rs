// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-supply`: CI downloads are pinned by digest and installers carry no scripts
//! (ADR-16852, `docs/specs/21-tooling-and-packaging.md` § 10).
//!
//! - `unpinned-download`: a workflow step or a script fetches a file (`curl`, `wget`,
//!   `Invoke-WebRequest`, `gh release download`) and does not compare it with a SHA-256 written in
//!   the same step before the file is unpacked, moved or run. A tag or a version in the URL is not a
//!   pin: the file behind it can change.
//! - `piped-download`: a download that goes straight into another program; nothing can check it.
//! - `unpinned-image`: a container definition whose base image is named by a tag instead of a digest
//!   (ADR-16920). A tag moves; the digest is the content.
//! - `installer-script`: an installer definition or a package writer with a script action: an MSI
//!   custom action, an Inno Setup `[Run]` or `[Code]` section, an NSIS `Exec`, a `.pkg` scripts
//!   folder, an install script of a system package, or a shell script written by engine code.
//!   Such a script runs with the installer's rights, often as administrator, and no signature check
//!   of the installed files covers what it did.
//!
//! Package managers with their own digests or signatures (cargo's registry checksums with
//! `--locked`, apt, pacman, `rustup`, `sdkmanager`) are not downloads here. `uses:` actions that
//! name a tag instead of a commit are counted in the summary line, not judged.
//!
//! [`ALLOWLIST`] (`docs/ci/supply.toml`) lists what must stay, each with a reason. A row that
//! matches nothing is stale and fails the check.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;

use crate::det_scan::{blank_source, collect_module_files, rel_path, without_test_items};

/// Workspace-relative path of the allowlist.
pub const ALLOWLIST: &str = "docs/ci/supply.toml";

/// Folders whose workflow and script files are read for downloads.
const DOWNLOAD_ROOTS: &[&str] = &[".github", "docs/ci", "scripts", "tools"];

/// Folders whose files are read for installer definitions.
const INSTALLER_ROOTS: &[&str] = &[".github", "assets", "crates", "packaging", "scripts", "tools"];

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    /// Workspace-relative path.
    pub path: String,
    /// 1-based line.
    pub line: usize,
    /// `unpinned-download`, `piped-download`, `unpinned-image` or `installer-script`.
    pub rule: &'static str,
    /// The line, trimmed.
    pub text: String,
}

impl std::fmt::Display for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: [{}] {}", self.path, self.line, self.rule, self.text)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allowlist {
    #[serde(default)]
    allow: Vec<Allow>,
}

/// One finding that stays.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allow {
    path: String,
    rule: String,
    /// A substring of the line.
    text: String,
    reason: String,
}

/// The result of a scan of the tree.
#[derive(Debug, Default)]
pub struct Report {
    /// Workflow, script, installer and source files read.
    pub files: usize,
    /// Findings without an allowlist row.
    pub hits: Vec<Hit>,
    /// Findings an allowlist row covers.
    pub allowed: usize,
    /// `uses:` actions of other repositories that name a tag or a branch.
    pub actions_by_tag: usize,
    /// Allowlist rows that match nothing or give no reason.
    pub problems: Vec<String>,
}

/// Compile a constant pattern.
fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("constant pattern")
}

/// A download command at the start of a command.
static DOWNLOAD: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:^|[;&|({]|\b(?:then|do|else|if|sudo|run|exec|command|=)\s)\s*!?\s*(?:&\s*)?(?:[\w./\\:-]*[/\\])?(?:curl(?:\.exe)?|wget|aria2c|invoke-webrequest|iwr|invoke-restmethod|start-bitstransfer|gh\s+release\s+download)\s+(\S.*)",
    )
});
/// The computer itself.
static LOOPBACK: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"https?://(?:127\.0\.0\.1|localhost|\[::1\])[:/]"));
/// A program that reads the downloaded bytes from a pipe.
static PIPED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)\|\s*(?:sudo\s+)?(?:sh|bash|zsh|dash|python3?|perl|tar|bsdtar|gunzip|zstd|unzip|iex|invoke-expression)\b",
    )
});
/// A program that compares a file with a known digest.
static CHECK: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)(?:sha256sum|shasum\s+-a\s*256)\b.*(?:\s-[a-z]*c\b|--check)"));
/// A program that prints a digest and compares nothing.
static PRINTED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)get-filehash\b|openssl\s+dgst\s+-sha256"));
/// A comparison of two values in a script.
static COMPARED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\s-[ci]?(?:eq|ne)\s|\s[!=]=\s|\[[^\]]*\s=\s"));
/// A SHA-256 written out.
static DIGEST: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b[0-9a-fA-F]{64}\b"));
/// A command that uses a downloaded file, also as the first command of a container definition's `RUN` line.
static USE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:^\s*(?:run\s+)?|[;&|]\s*)\s*(?:sudo\s+)?(?:tar|bsdtar|unzip|7z|expand-archive|chmod|mv|cp|install|sh|bash|dpkg|msiexec|start-process|installer)\b",
    )
});
/// An action of another repository: `owner/name@ref`.
static ACTION: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*(?:-\s+)?uses:\s*([\w.-]+/[\w./-]+)@(\S+)"));
/// `run:` of a workflow step, with the text on the same line.
static RUN: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(\s*(?:-\s+)?)run:\s*(.*)$"));

/// Script actions of installer definition files, by extension.
const INSTALLER_ACTIONS: &[(&[&str], &str)] = &[
    (
        &["wxs", "wxi", "wxl"],
        r"(?i)<(?:\w+:)?(?:CustomAction|Custom|ExePackage|SetupCustomAction)\b",
    ),
    (
        &["iss", "isl"],
        r"(?i)^\s*\[(?:Run|UninstallRun|Code)\]|\b(?:BeforeInstall|AfterInstall)\s*:",
    ),
    (
        &["nsi", "nsh"],
        r"(?i)^\s*(?:Exec|ExecWait|ExecShell|ExecShellWait|nsExec::\w+|System::Call)\b",
    ),
    (
        &["spec"],
        r"^%(?:pre|post|preun|postun|pretrans|posttrans|trigger\w*)\b",
    ),
    (&["pkgproj"], r"(?i)(?:PRE|POST)INSTALL"),
];

/// Files that are the script of a system package.
const MAINTAINER_SCRIPTS: &[&str] = &[
    "postinst",
    "preinst",
    "postrm",
    "prerm",
    "postinstall",
    "preinstall",
    "postupgrade",
    "preupgrade",
];

/// Text in a string literal of engine code that writes a script or a script action into a package.
static WRITER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^#!\s*/|^@echo off|<CustomAction\b|^\[(?:Run|UninstallRun|Code)\]|\bExecWait\b|^--scripts$|^(?:postinst|preinst|postrm|prerm|postinstall|preinstall)$|^%post(?:un)?$",
    )
});

/// The logical lines of a script: `(1-based line, text)`, comment lines left out, a line that ends
/// in a continuation joined with the next.
fn logical_lines<'a>(lines: impl Iterator<Item = (usize, &'a str)>) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut open = false;
    for (number, line) in lines {
        let line = line.trim();
        if !open && line.starts_with('#') {
            continue;
        }
        let (body, continued) = match line.strip_suffix('\\').or_else(|| line.strip_suffix('`')) {
            Some(body) => (body.trim_end(), true),
            None => (line, false),
        };
        match out.last_mut().filter(|_| open) {
            Some((_, text)) => {
                text.push(' ');
                text.push_str(body);
            }
            None => out.push((number, body.to_owned())),
        }
        open = continued;
    }
    out
}

/// Whether a digest check comes before the first use of the downloaded file. `lines` starts with the rest of the
/// download's own line.
fn checked_in_time<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut printed = false;
    for line in lines {
        let print = PRINTED.find(line).map(|m| m.start());
        let compared = if printed {
            COMPARED.find(line).map(|m| m.start())
        } else {
            print.filter(|_| COMPARED.is_match(line) || DIGEST.is_match(line))
        };
        printed |= print.is_some();
        let check = [CHECK.find(line).map(|m| m.start()), compared]
            .into_iter()
            .flatten()
            .min();
        match (check, USE.find(line).map(|m| m.start())) {
            (Some(check), used) => return used.is_none_or(|used| check < used),
            (None, Some(_)) => return false,
            (None, None) => {}
        }
    }
    false
}

/// The downloads of one script (a `run:` block or a whole script file) that nothing checks.
fn scan_script(path: &str, lines: &[(usize, String)], hits: &mut Vec<Hit>) {
    let mut digests_used = 0;
    for (i, (number, text)) in lines.iter().enumerate() {
        let Some(command) = DOWNLOAD.captures(text).and_then(|c| c.get(1)) else {
            continue;
        };
        let command = command.as_str();
        if LOOPBACK.is_match(command) || matches!(command.trim(), "--version" | "--help") {
            continue;
        }
        let rule = if PIPED.is_match(command) {
            Some("piped-download")
        } else {
            // The check comes first, or the unchecked file is already in use.
            let rest = lines[i + 1..].iter().map(|(_, l)| l.as_str());
            let in_time = checked_in_time(std::iter::once(command).chain(rest));
            // One digest per download: a second file needs its own.
            let digests: usize = lines.iter().map(|(_, l)| DIGEST.find_iter(l).count()).sum();
            digests_used += 1;
            (!in_time || digests < digests_used).then_some("unpinned-download")
        };
        if let Some(rule) = rule {
            hits.push(Hit {
                path: path.to_owned(),
                line: *number,
                rule,
                text: text.clone(),
            });
        }
    }
}

/// Scan a workflow or composite action, one step's script at a time. Returns the number of actions
/// named by tag.
fn scan_workflow(path: &str, text: &str, hits: &mut Vec<Hit>) -> usize {
    let lines: Vec<&str> = text.lines().collect();
    let mut by_tag = 0;
    let mut i = 0;
    while i < lines.len() {
        if let Some(action) = ACTION.captures(lines[i]) {
            let commit = action
                .get(2)
                .is_some_and(|r| r.as_str().len() == 40 && r.as_str().bytes().all(|b| b.is_ascii_hexdigit()));
            by_tag += usize::from(!commit);
        }
        let Some(run) = RUN.captures(lines[i]) else {
            i += 1;
            continue;
        };
        let indent = run.get(1).map_or(0, |m| m.as_str().len());
        let rest = run.get(2).map_or("", |m| m.as_str());
        let mut script = Vec::new();
        if !rest.starts_with(['|', '>']) {
            script.push((i + 1, rest));
        }
        i += 1;
        while i < lines.len() {
            let line = lines[i];
            let deeper = line.len() - line.trim_start().len() > indent;
            if !line.trim().is_empty() && !deeper {
                break;
            }
            script.push((i + 1, line));
            i += 1;
        }
        scan_script(path, &logical_lines(script.into_iter()), hits);
    }
    by_tag
}

/// Scan an installer definition file, or a file whose name makes it a package's script.
fn scan_installer(path: &str, text: &str, hits: &mut Vec<Hit>) {
    let name = path.rsplit('/').next().unwrap_or(path);
    if MAINTAINER_SCRIPTS.contains(&name) {
        hits.push(Hit {
            path: path.to_owned(),
            line: 1,
            rule: "installer-script",
            text: format!("{name}: {}", text.lines().next().unwrap_or_default().trim()),
        });
        return;
    }
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    let Some((_, actions)) = INSTALLER_ACTIONS
        .iter()
        .find(|(extensions, _)| extensions.contains(&extension.as_str()))
    else {
        return;
    };
    let actions = pattern(actions);
    for (i, line) in text.lines().enumerate() {
        if actions.is_match(line) {
            hits.push(Hit {
                path: path.to_owned(),
                line: i + 1,
                rule: "installer-script",
                text: line.trim().to_owned(),
            });
        }
    }
}

/// Scan the string literals of an engine source file for scripts written into packages.
fn scan_writer(path: &str, text: &str, hits: &mut Vec<Hit>) {
    let blanked = without_test_items(&blank_source(text).0);
    let chars: Vec<char> = text.chars().collect();
    let quotes: Vec<usize> = blanked
        .chars()
        .enumerate()
        .filter(|(_, c)| *c == '"')
        .map(|(i, _)| i)
        .collect();
    for [open, close] in quotes.as_chunks::<2>().0 {
        let literal: String = chars[open + 1..*close].iter().collect();
        if WRITER.is_match(literal.trim_start()) {
            let line = chars[..*open].iter().filter(|c| **c == '\n').count() + 1;
            hits.push(Hit {
                path: path.to_owned(),
                line,
                rule: "installer-script",
                text: text.lines().nth(line - 1).unwrap_or_default().trim().to_owned(),
            });
        }
    }
}

/// The files under `dir`, build output and hidden folders below it left out.
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = read.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if path.is_symlink() {
            continue;
        }
        if path.is_dir() {
            if name != "target" && name != "node_modules" && !name.starts_with('.') {
                files_under(&path, out);
            }
        } else {
            out.push(path);
        }
    }
}

/// The base images of a container definition that no digest pins. A stage of the same file, `scratch` and an
/// image given by a build argument's digest (`FROM base`, `FROM x@${DIGEST}`) are not findings.
fn scan_images(path: &str, lines: &[(usize, String)], hits: &mut Vec<Hit>) {
    let mut stages: Vec<String> = vec!["scratch".to_owned()];
    for (number, text) in lines {
        let mut words = text.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("from")) {
            continue;
        }
        let words: Vec<&str> = words.filter(|w| !w.starts_with("--")).collect();
        let Some(image) = words.first() else { continue };
        if !image.contains('@') && !stages.iter().any(|s| s.eq_ignore_ascii_case(image)) {
            hits.push(Hit {
                path: path.to_owned(),
                line: *number,
                rule: "unpinned-image",
                text: text.clone(),
            });
        }
        if let [_, keyword, name, ..] = words[..]
            && keyword.eq_ignore_ascii_case("as")
        {
            stages.push(name.to_owned());
        }
    }
}

/// Whether a file is a container definition (`Containerfile`, `Dockerfile`, or either with a suffix).
fn is_container_file(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    ["Containerfile", "Dockerfile"].iter().any(|kind| {
        name.strip_prefix(kind)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Whether a file under a download root is a workflow, a script, or neither.
fn download_kind(rel: &str) -> Option<bool> {
    if is_container_file(rel) {
        return Some(false);
    }
    let extension = rel.rsplit_once('.').map_or("", |(_, e)| e);
    match extension {
        "yml" | "yaml" => Some(true),
        "sh" | "bash" | "ps1" | "psm1" | "bat" | "cmd" => Some(false),
        _ => None,
    }
}

/// Whether the installer rules read a file: definitions by extension, scripts by name.
fn is_installer_file(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    MAINTAINER_SCRIPTS.contains(&name)
        || INSTALLER_ACTIONS
            .iter()
            .any(|(extensions, _)| extensions.contains(&extension.as_str()))
}

/// Scan the tree at `root` against the allowlist.
pub fn scan(root: &Path) -> Result<Report> {
    let allow: Allowlist = match std::fs::read_to_string(root.join(ALLOWLIST)) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {ALLOWLIST}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Allowlist::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {ALLOWLIST}")),
    };
    let mut report = Report::default();
    let mut hits = Vec::new();
    // A script or a definition that is not UTF-8 is still read: the patterns are ASCII.
    let read = |path: &Path| -> Result<String> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    for dir in DOWNLOAD_ROOTS {
        let mut files = Vec::new();
        files_under(&root.join(dir), &mut files);
        for file in files {
            let rel = rel_path(root, &file);
            let Some(workflow) = download_kind(&rel) else {
                continue;
            };
            report.files += 1;
            let text = read(&file)?;
            if workflow {
                report.actions_by_tag += scan_workflow(&rel, &text, &mut hits);
            } else {
                let lines = logical_lines(text.lines().enumerate().map(|(i, l)| (i + 1, l)));
                scan_script(&rel, &lines, &mut hits);
                if is_container_file(&rel) {
                    scan_images(&rel, &lines, &mut hits);
                }
            }
        }
    }
    for dir in INSTALLER_ROOTS {
        let mut files = Vec::new();
        files_under(&root.join(dir), &mut files);
        for file in files {
            let rel = rel_path(root, &file);
            if is_installer_file(&rel) {
                report.files += 1;
                scan_installer(&rel, &read(&file)?, &mut hits);
            }
        }
    }
    let mut sources = Vec::new();
    let crates = root.join("crates");
    if let Ok(read_dir) = std::fs::read_dir(&crates) {
        for dir in read_dir.filter_map(|e| e.ok().map(|e| e.path())) {
            // Test support never writes a package.
            if dir.file_name().is_some_and(|n| n != "regia_test_utils") {
                collect_module_files(&dir.join("src"), &mut sources);
            }
        }
    }
    sources.sort();
    for file in sources {
        let rel = rel_path(root, &file);
        if rel.ends_with("/tests.rs") || rel.ends_with("_tests.rs") || rel.contains("/tests/") {
            continue;
        }
        report.files += 1;
        scan_writer(&rel, &read(&file)?, &mut hits);
    }
    hits.sort();
    let mut used = vec![false; allow.allow.len()];
    for hit in hits {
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
    for (row, used) in allow.allow.iter().zip(used) {
        if row.reason.trim().is_empty() || row.text.trim().is_empty() {
            report.problems.push(format!(
                "the row for {} `{}` needs a text and a reason",
                row.path, row.text
            ));
        }
        if !used {
            report.problems.push(format!(
                "stale row: {} [{}] `{}` matches nothing",
                row.path, row.rule, row.text
            ));
        }
    }
    Ok(report)
}

/// Run the check: print every finding and every allowlist problem; exit 1 when there is one.
pub fn run(root: &Path) -> Result<ExitCode> {
    let report = scan(root)?;
    for hit in &report.hits {
        println!("{hit}");
    }
    for problem in &report.problems {
        println!("{ALLOWLIST}: {problem}");
    }
    let counts = format!(
        "{} files, {} allowlisted, {} actions named by tag",
        report.files, report.allowed, report.actions_by_tag
    );
    if report.hits.is_empty() && report.problems.is_empty() {
        println!("check-supply: ok ({counts})");
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "check-supply: {} finding(s) and {} allowlist problem(s) ({counts}); compare a download with its SHA-256 \
         in the same step (`echo \"<sha256>  <file>\" | sha256sum -c -`) before it is used, keep scripts out of \
         installers, or add a row with a reason to {ALLOWLIST}",
        report.hits.len(),
        report.problems.len()
    );
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::unique_temp_dir;

    const DIGEST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn step(lines: &[&str]) -> String {
        let mut text = String::from("jobs:\n  a:\n    steps:\n      - name: tool\n        run: |\n");
        for line in lines {
            text.push_str("          ");
            text.push_str(line);
            text.push('\n');
        }
        text.push_str("      - uses: actions/checkout@v4\n");
        text
    }

    fn rules(text: &str) -> Vec<&'static str> {
        let mut hits = Vec::new();
        scan_workflow(".github/workflows/x.yml", text, &mut hits);
        hits.into_iter().map(|h| h.rule).collect()
    }

    #[test]
    fn a_download_needs_its_digest_in_the_step_before_it_is_used() {
        let get = "curl -sSfL -o /tmp/tool.tar.gz https://example.invalid/tool-v1.tar.gz";
        let check = format!("echo \"{DIGEST_A}  /tmp/tool.tar.gz\" | sha256sum -c -");
        let unpack = "tar -xzf /tmp/tool.tar.gz -C /opt";
        assert_eq!(rules(&step(&[get, unpack])), ["unpinned-download"]);
        assert!(rules(&step(&[get, &check, unpack])).is_empty());
        // Checked after it was unpacked, or against a digest that is not written down.
        assert_eq!(rules(&step(&[get, unpack, &check])), ["unpinned-download"]);
        assert_eq!(
            rules(&step(&[get, "sha256sum -c tool.sha256", unpack])),
            ["unpinned-download"]
        );
        // The second file has no digest of its own.
        assert_eq!(rules(&step(&[get, get, &check, unpack])), ["unpinned-download"]);
        // A digest in another step does not count.
        let two = step(&[get]) + &step(&[&check]);
        assert_eq!(rules(&two), ["unpinned-download"]);
    }

    #[test]
    fn a_continued_a_piped_and_a_one_line_download_are_found() {
        assert_eq!(
            rules(&step(&["curl -fsSL \\", "  https://example.invalid/i.sh | bash"])),
            ["piped-download"]
        );
        assert_eq!(
            rules("    steps:\n      - run: wget https://example.invalid/a.zip\n"),
            ["unpinned-download"]
        );
        assert!(
            rules(&step(&[
                "# curl https://example.invalid/a.zip",
                "curl -s http://127.0.0.1:7777/ready",
                "sudo apt-get install -y curl",
            ]))
            .is_empty()
        );
    }

    #[test]
    fn a_container_definition_pins_its_base_and_its_downloads() {
        let found = |text: &str| {
            let lines = logical_lines(text.lines().enumerate().map(|(i, l)| (i + 1, l)));
            let mut hits = Vec::new();
            scan_script("tools/x/Containerfile", &lines, &mut hits);
            scan_images("tools/x/Containerfile", &lines, &mut hits);
            hits.into_iter().map(|h| (h.rule, h.line)).collect::<Vec<_>>()
        };
        assert_eq!(found("# base\nFROM debian:bookworm\n"), [("unpinned-image", 2)]);
        let pinned = format!(
            "FROM --platform=linux/amd64 debian@sha256:{DIGEST_A} AS base\nFROM base\nFROM scratch\n"
        );
        assert!(found(&pinned).is_empty());
        let get = "RUN curl -sSfL -o /tmp/t https://example.invalid/t";
        assert_eq!(
            found(&format!("{get} \\\n    && chmod +x /tmp/t\n")),
            [("unpinned-download", 1)]
        );
        assert!(
            found(&format!(
                "{get} \\\n    && echo \"{DIGEST_A}  /tmp/t\" | sha256sum -c - \\\n    && chmod +x /tmp/t\n"
            ))
            .is_empty()
        );
        for late in [
            format!(
                "{get} \\\n    && chmod +x /tmp/t \\\n    && echo \"{DIGEST_A}  /tmp/t\" | sha256sum -c -\n"
            ),
            format!("{get}\nRUN chmod +x /tmp/t && echo \"{DIGEST_A}  /tmp/t\" | sha256sum -c -\n"),
            format!("{get}\nRUN openssl dgst -sha256 /tmp/t\n# {DIGEST_A}\nRUN chmod +x /tmp/t\n"),
        ] {
            assert_eq!(found(&late), [("unpinned-download", 1)], "{late}");
        }
        assert!(
            found(&format!(
                "{get}\nRUN a=$(openssl dgst -sha256 -r /tmp/t)\nRUN [ \"${{a%% *}}\" = {DIGEST_A} ]\nRUN chmod +x /tmp/t\n"
            ))
            .is_empty()
        );
        for spelled in [
            "RUN /usr/bin/curl -o t https://x.invalid/t",
            "RUN command curl -o t https://x.invalid/t",
        ] {
            assert_eq!(found(spelled), [("unpinned-download", 1)], "{spelled}");
        }
        assert!(found("RUN sudo apt-get install -y curl git\n").is_empty());
        assert!(is_container_file("tools/x/Containerfile") && is_container_file("Dockerfile.arm"));
        assert!(!is_container_file("tools/x/Containerfiles.md"));
    }

    #[test]
    fn actions_named_by_tag_are_counted() {
        let text = format!(
            "steps:\n  - uses: a/b@v2\n  - uses: a/b@{}\n  - uses: ./.github/actions/x\n",
            "0".repeat(40)
        );
        assert_eq!(scan_workflow("x.yml", &text, &mut Vec::new()), 1);
    }

    #[test]
    fn installer_scripts_are_found() {
        let found = |path: &str, text: &str| {
            let mut hits = Vec::new();
            scan_installer(path, text, &mut hits);
            hits.len()
        };
        assert_eq!(found("p/a.wxs", "<Wix>\n<CustomAction Id=\"x\"/>\n</Wix>"), 1);
        assert_eq!(found("p/a.wxs", "<Wix>\n<File Id=\"x\"/>\n</Wix>"), 0);
        assert_eq!(found("p/a.iss", "[Files]\n[Run]\n"), 1);
        assert_eq!(found("p/a.nsi", "  ExecWait '\"x.exe\"'\n  File x\n"), 1);
        assert_eq!(found("debian/postinst", "#!/bin/sh\n"), 1);

        let written = |text: &str| {
            let mut hits = Vec::new();
            scan_writer("crates/x/src/a.rs", text, &mut hits);
            hits.len()
        };
        assert_eq!(written("fn f() -> &'static str { \"#!/bin/sh\\nexec x\\n\" }"), 1);
        assert_eq!(written("fn f() { cmd.args([\"--scripts\", dir]); }"), 1);
        assert_eq!(
            written("#[cfg(test)]\nmod t { fn f() -> &'static str { \"#!/bin/sh\" } }"),
            0
        );
    }

    #[test]
    fn a_tree_fails_until_its_findings_have_a_row_with_a_reason() {
        let dir = unique_temp_dir("supply");
        let workflows = dir.join(".github/workflows");
        std::fs::create_dir_all(&workflows).expect("workflow folder");
        std::fs::create_dir_all(dir.join("docs/ci")).expect("docs folder");
        std::fs::write(
            workflows.join("ci.yml"),
            step(&["curl -o a.zip https://example.invalid/a.zip", "unzip a.zip"]),
        )
        .expect("workflow");
        assert_eq!(run(&dir).expect("run"), ExitCode::FAILURE);
        let row = |text: &str, reason: &str| {
            format!(
                "[[allow]]\npath = \".github/workflows/ci.yml\"\nrule = \"unpinned-download\"\ntext = \"{text}\"\nreason = \"{reason}\"\n"
            )
        };
        let list = dir.join(ALLOWLIST);
        std::fs::write(&list, row("invalid/a.zip", "a reason")).expect("allowlist");
        assert_eq!(run(&dir).expect("run"), ExitCode::SUCCESS);
        std::fs::write(&list, row("invalid/a.zip", "")).expect("allowlist");
        assert_eq!(scan(&dir).expect("scan").problems.len(), 1);
        std::fs::write(&list, row("invalid/a.zip", "a") + &row("b.zip", "a reason")).expect("allowlist");
        assert_eq!(scan(&dir).expect("scan").problems.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_repository_passes() {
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
