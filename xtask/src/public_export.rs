// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask public-export`: the public repository's single-commit snapshot of one revision
//! (ADR-10229, spec 125 § 11).
//!
//! The export is the revision's tracked files (read from git, never the working tree) filtered by
//! the reviewed manifest `xtask/public-export.toml`:
//!
//! - `exclude` globs drop internal material (orchestration, farm bookkeeping, the builder manual);
//! - `scrub` rules rewrite private host names and paths in the files that are kept (in source
//!   files only inside `//` comments, so code and test data are never changed);
//! - `drop_self_hosted_jobs` rewrites the `hosted_runner` label sets to GitHub-hosted labels, then
//!   removes the `drop_jobs` and every workflow job that still needs self-hosted
//!   runners (ADR-11157: the public repository never runs on them);
//! - Rust files a `code` scrub changed are re-formatted with rustfmt (a shorter path can join lines);
//! - markdown fragments are rewritten so each one is the slug of the heading after the scrub
//!   (ADR-15637);
//! - an excluded `docs/decisions.md` is exported as `## ADR-<n>` headings with no decision text
//!   (ADR-15637);
//! - the `overlay` directories are copied over the export (in order; by default over the root) (the user-facing `AGENTS.md` and
//!   `CLAUDE.md` replace the builder manual).
//!
//! `--check DIR` scans an export and reports every hit as `file:line [rule] detail`: the manifest's
//! `rule` patterns (private hosts and paths, farm talk, secrets, engine names), `hashed` terms
//! (names that must never be printed, stored only as BLAKE3 digests of their lowercase words),
//! files over `max_file_bytes`, missing `required` files, an `AGENTS.md` without the user-manual
//! marker line, broken relative links in the root entry files, and `include_str!`/`include_bytes!`
//! targets the export dropped, every workflow `runs-on` that is not a GitHub-hosted label (a
//! self-hosted or custom label, a runner group, a matrix value or expression it cannot resolve)
//! and, when the export has a `Cargo.toml`, every file `cargo fmt --check` would change. Rules
//! print the matched text unless they are marked `redact`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;

/// The manifest's path in the repository.
pub const MANIFEST_PATH: &str = "xtask/public-export.toml";

/// Command-line arguments of `cargo xtask public-export`.
#[derive(clap::Args, Debug, Default)]
pub struct Args {
    /// Revision to export (a commit, tag or branch). Required with `--out`.
    #[arg(long)]
    pub rev: Option<String>,
    /// Directory to write the export to. It must not exist or be empty.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Scan an export directory and fail on any hit (may be combined with `--out` to check what was just written).
    #[arg(long)]
    pub check: Option<PathBuf>,
    /// Manifest to use instead of `xtask/public-export.toml` at the revision.
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Git repository to read the revision from (default: this workspace).
    #[arg(long)]
    pub repo: Option<PathBuf>,
    /// Print the `[[hashed]]` entries for a term that must never be printed (one for the spaced words, one joined).
    #[arg(long)]
    pub hash_term: Option<String>,
    /// Make the `--out` export a local git repository holding one commit with no parent, after a
    /// credential scan and the manifest's checks find nothing (needs `--author`). Nothing is pushed.
    #[arg(long, requires = "out", requires = "author")]
    pub commit: bool,
    /// Author and committer of the snapshot commit, `Name <email>`.
    #[arg(long, requires = "commit")]
    pub author: Option<String>,
    /// Message of the snapshot commit (default: `Regia Engine source snapshot`).
    #[arg(long, requires = "commit")]
    pub message: Option<String>,
    /// Branch of the snapshot commit (default: `main`).
    #[arg(long, requires = "commit")]
    pub branch: Option<String>,
    /// Make the `--commit` snapshot the alpha handout (ADR-12456): the start page
    /// `ALPHA-HANDOUT.md` at the root, which must link both alpha intake pages, and every relative
    /// link on it must name a file of the snapshot.
    #[arg(long, requires = "commit")]
    pub handout: bool,
}

/// The reviewed export manifest (`xtask/public-export.toml`).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Globs of tracked paths left out of the export.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Globs that are kept even when an `exclude` glob matches them.
    #[serde(default)]
    pub keep: Vec<String>,
    /// Frozen binary fixture globs encoded as whitespace-separated hex bytes in `<path>.hex`.
    /// Decoding restores every original byte, including historical signatures and opaque strings.
    #[serde(default)]
    pub hex_fixture: Vec<String>,
    /// Tracked directories copied into the export (`from` is not exported itself), in order: a
    /// later overlay replaces an earlier one's file.
    #[serde(default)]
    pub overlay: Vec<Overlay>,
    /// Workflow globs whose `runs-on: [self-hosted, ...]` jobs are removed; a file left with no job is dropped.
    #[serde(default)]
    pub drop_self_hosted_jobs: Vec<String>,
    /// Self-hosted label sets rewritten to a GitHub-hosted label in those workflows before the
    /// self-hosted jobs are dropped (ADR-11157: the public repository never runs on self-hosted runners).
    #[serde(default)]
    pub hosted_runner: Vec<HostedRunner>,
    /// Workflow jobs (`path:job`) left out of the export even on a GitHub-hosted runner, each with a
    /// reviewed reason in the manifest (a job a hosted runner cannot finish).
    #[serde(default)]
    pub drop_jobs: Vec<String>,
    /// Text rewrites applied to exported files.
    #[serde(default)]
    pub scrub: Vec<Scrub>,
    /// Globs of data files whose values tests compare with Rust literals (a budget name, a keep-list
    /// path): only the `code` rewrites apply to them, on every line and whatever the rule's `paths`,
    /// so the value and the code that names it change the same way (ADR-11157). A prose rewrite
    /// there would leave the test looking for a name the file no longer holds.
    #[serde(default)]
    pub data_as_code: Vec<String>,
    /// Export directories (`.` for the root) whose `llms.txt` and `llms-full.txt` are written again
    /// from the exported book: they mirror it, and a scrub limited to `book/**` changes the book but
    /// not the copies, so `llms-txt --check` would fail in the public tree (ADR-11157).
    #[serde(default)]
    pub regenerate_llms_txt: Vec<String>,
    /// Checks `--check` runs on every exported text file.
    #[serde(default)]
    pub rule: Vec<Rule>,
    /// Terms checked by digest only.
    #[serde(default)]
    pub hashed: Vec<Hashed>,
    /// Files the export must contain (the licence set).
    #[serde(default)]
    pub required: Vec<String>,
    /// Root files whose relative Markdown links must resolve inside the export.
    #[serde(default)]
    pub link_check: Vec<String>,
    /// A line the root `AGENTS.md` must contain (the user manual, not the builder manual).
    #[serde(default)]
    pub agents_marker: Option<String>,
    /// Rust files whose `include_str!`/`include_bytes!` text is test data the per-line check cannot
    /// tell from code (inside multi-line raw strings), each with a reviewed reason in the manifest.
    #[serde(default)]
    pub include_skip: Vec<String>,
    /// Largest file the export may hold, in bytes.
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    /// Path renames applied to every exported path, in order (ADR-12053): a file whose name
    /// carries a private name ships under a neutral one. The code that names the file (a `mod`
    /// line, a `[[test]] path`, an `include_str!`) needs a matching `code` scrub; `--check` then
    /// reports an include the rename broke, and two files renamed onto one path fail the export.
    #[serde(default)]
    pub rename: Vec<Rename>,
}

/// One export path rename (ADR-12053).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    /// Regular expression matched against the whole `/`-separated export path.
    pub pattern: String,
    /// Replacement (`$1` style groups allowed).
    pub replace: String,
}

/// Compiled path renames.
pub struct Renamer(Vec<(Regex, String)>);

impl Renamer {
    /// Compile a manifest's renames.
    pub fn new(manifest: &Manifest) -> Result<Self> {
        let mut rules = Vec::new();
        for r in &manifest.rename {
            let re = Regex::new(&r.pattern).with_context(|| format!("rename pattern `{}`", r.pattern))?;
            rules.push((re, r.replace.clone()));
        }
        Ok(Self(rules))
    }

    /// The export path of `path` (the same path when no rename matches).
    pub fn apply(&self, path: &str) -> String {
        let mut out = path.to_string();
        for (re, replace) in &self.0 {
            if re.is_match(&out) {
                out = re.replace_all(&out, replace.as_str()).into_owned();
            }
        }
        out
    }
}

/// One overlay directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    /// Tracked directory whose files are copied.
    pub from: String,
    /// Export directory they land in (empty: the root).
    #[serde(default)]
    pub to: String,
    /// Also export `from` itself (ADR-11157): the checks that read the overlay's sources
    /// (`onboarding-lint`, `llms-txt --check`, the AI readme tests) run in the public tree too.
    #[serde(default)]
    pub keep_source: bool,
}

/// A self-hosted `runs-on` label set and the GitHub-hosted label the export uses instead.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedRunner {
    /// The private labels, matched as a set (order and case do not matter).
    pub self_hosted: Vec<String>,
    /// The GitHub-hosted label written in their place (for example `ubuntu-24.04`).
    pub hosted: String,
}

/// One text rewrite.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scrub {
    /// Globs of the files it applies to (all text files when empty).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Globs of files it never touches.
    #[serde(default)]
    pub skip: Vec<String>,
    /// Regular expression to replace.
    pub pattern: String,
    /// Replacement (`$1` style groups allowed).
    pub replace: String,
    /// Also rewrite code lines of Rust and WGSL files, not only `//` comments. Only for
    /// identifier-safe replacements applied the same way to a value and the tests that read it.
    #[serde(default)]
    pub code: bool,
    /// Apply to the complete file, including newlines. Requires `code` and nonempty `paths`.
    #[serde(default)]
    pub whole_file: bool,
    /// Rewrite the bytes of binary files instead of text. Needs `paths`, and every match must be
    /// replaced by the same number of bytes so that offsets inside the file stay valid.
    #[serde(default)]
    pub binary: bool,
}

/// One `--check` rule.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Short id printed in each hit.
    pub id: String,
    /// Regular expression that must not match.
    pub pattern: String,
    /// Globs the rule applies to (all text files when empty).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Globs the rule does not apply to, each with a reviewed reason in the manifest.
    #[serde(default)]
    pub skip: Vec<String>,
    /// Exact matched strings that are fine (for example a placeholder address).
    #[serde(default)]
    pub allow: Vec<String>,
    /// A regular expression a whole match may fit to be fine (for example the reserved example domains).
    #[serde(default)]
    pub allow_pattern: Option<String>,
    /// Do not print the matched text in the report.
    #[serde(default)]
    pub redact: bool,
}

/// A term checked by digest: the BLAKE3 of its lowercase words joined by one space.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hashed {
    /// What the report calls it (never the term itself).
    pub label: String,
    /// Number of words in the term.
    pub words: usize,
    /// BLAKE3 hex digest of the term's first word.
    pub first: String,
    /// BLAKE3 hex digest of the whole term.
    pub blake3: String,
}

/// One `--check` finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    /// Export-relative path with `/` separators.
    pub path: String,
    /// 1-based line, 0 for whole-file findings.
    pub line: usize,
    /// Rule id.
    pub rule: String,
    /// What matched (or the label of a redacted or hashed rule).
    pub detail: String,
}

impl std::fmt::Display for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "{} [{}] {}", self.path, self.rule, self.detail)
        } else {
            write!(f, "{}:{} [{}] {}", self.path, self.line, self.rule, self.detail)
        }
    }
}

/// What an export wrote.
#[derive(Debug, Default, Clone)]
pub struct ExportSummary {
    /// Files written.
    pub files: usize,
    /// Bytes written.
    pub bytes: u64,
    /// Tracked files left out by `exclude`.
    pub excluded: usize,
    /// Files a scrub rule changed.
    pub scrubbed: usize,
    /// Workflow jobs removed.
    pub dropped_jobs: Vec<String>,
    /// Workflow jobs whose self-hosted `runs-on` became a GitHub-hosted label (`path:job`).
    pub hosted_jobs: Vec<String>,
    /// Rust files a code scrub changed, re-formatted with rustfmt.
    pub formatted: usize,
    /// The overlay came from the working tree because the revision has no overlay directory.
    pub overlay_from_worktree: bool,
    /// Files written under a `rename`d path.
    pub renamed: usize,
}

/// Parse a manifest.
pub fn parse_manifest(text: &str) -> Result<Manifest> {
    toml::from_str(text).context("parse the public-export manifest")
}

/// A compiled glob (`**` any number of path segments, `*` within one segment, `?` one character).
#[derive(Debug, Clone)]
pub struct Glob(Regex);

impl Glob {
    /// Compile a glob. A trailing `/` means the directory and everything under it.
    pub fn new(glob: &str) -> Result<Self> {
        let glob = glob.strip_prefix("./").unwrap_or(glob);
        let owned;
        let glob = if let Some(dir) = glob.strip_suffix('/') {
            owned = format!("{dir}/**");
            owned.as_str()
        } else {
            glob
        };
        let mut re = String::from("^");
        let chars: Vec<char> = glob.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '*' && chars.get(i + 1) == Some(&'*') {
                let at_start = i == 0 || chars[i - 1] == '/';
                if at_start && chars.get(i + 2) == Some(&'/') {
                    re.push_str("(?:.*/)?");
                    i += 3;
                    continue;
                }
                re.push_str(".*");
                i += 2;
                continue;
            }
            match c {
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                c => re.push_str(&regex::escape(&c.to_string())),
            }
            i += 1;
        }
        re.push('$');
        Ok(Self(Regex::new(&re).with_context(|| format!("glob `{glob}`"))?))
    }

    /// Whether a `/`-separated relative path matches.
    pub fn matches(&self, path: &str) -> bool {
        self.0.is_match(path)
    }
}

fn globs(list: &[String]) -> Result<Vec<Glob>> {
    list.iter().map(|g| Glob::new(g)).collect()
}

fn any_match(globs: &[Glob], path: &str) -> bool {
    globs.iter().any(|g| g.matches(path))
}

/// Whether bytes look like text: valid UTF-8 with no NUL byte.
pub fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

fn is_comment_scrubbed(path: &str) -> bool {
    [".rs", ".wgsl"].iter().any(|ext| path.ends_with(ext))
}

struct ScrubRule {
    paths: Vec<Glob>,
    skip: Vec<Glob>,
    re: Regex,
    replace: String,
    code: bool,
    whole_file: bool,
}

struct BinaryRule {
    paths: Vec<Glob>,
    skip: Vec<Glob>,
    re: regex::bytes::Regex,
    replace: Vec<u8>,
}

/// Compiled scrub rules.
pub struct Scrubber {
    rules: Vec<ScrubRule>,
    binary: Vec<BinaryRule>,
    data_as_code: Vec<Glob>,
}

impl Scrubber {
    /// Compile a manifest's scrub rules.
    pub fn new(manifest: &Manifest) -> Result<Self> {
        let mut rules = Vec::new();
        let mut binary = Vec::new();
        for s in &manifest.scrub {
            if s.whole_file && (s.binary || !s.code || s.paths.is_empty()) {
                bail!("whole-file scrubs require code = true, nonempty paths and text input");
            }
            if s.binary {
                if s.paths.is_empty() {
                    bail!("binary scrub `{}` needs `paths`", s.pattern);
                }
                let re = regex::bytes::Regex::new(&s.pattern)
                    .with_context(|| format!("scrub pattern `{}`", s.pattern))?;
                binary.push(BinaryRule {
                    paths: globs(&s.paths)?,
                    skip: globs(&s.skip)?,
                    re,
                    replace: s.replace.clone().into_bytes(),
                });
                continue;
            }
            let re = Regex::new(&s.pattern).with_context(|| format!("scrub pattern `{}`", s.pattern))?;
            rules.push(ScrubRule {
                paths: globs(&s.paths)?,
                skip: globs(&s.skip)?,
                re,
                replace: s.replace.clone(),
                code: s.code,
                whole_file: s.whole_file,
            });
        }
        Ok(Self {
            rules,
            binary,
            data_as_code: globs(&manifest.data_as_code)?,
        })
    }

    /// Rewrite one binary file's bytes with the `binary` rules. A replacement whose length
    /// differs from its match is an error.
    pub fn apply_binary(&self, path: &str, data: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut out = data.to_vec();
        for r in &self.binary {
            if !any_match(&r.paths, path) || any_match(&r.skip, path) {
                continue;
            }
            if r.re.find_iter(&out).any(|m| m.len() != r.replace.len()) {
                bail!(
                    "binary scrub `{}` would change the length of `{path}`",
                    r.re.as_str()
                );
            }
            out =
                r.re.replace_all(&out, regex::bytes::NoExpand(&r.replace))
                    .into_owned();
        }
        Ok((out != data).then_some(out))
    }

    /// Rewrite one file's text. Rust and WGSL files are only rewritten inside `//` comment lines,
    /// except by rules marked `code`.
    pub fn apply(&self, path: &str, text: &str) -> Option<String> {
        self.apply_code(path, text).map(|(t, _)| t)
    }

    /// [`Scrubber::apply`], also telling whether a code line (not only a comment) of a Rust or
    /// WGSL file changed: such a file may need rustfmt again (a shorter path can join two lines).
    /// A rule spanning lines reports possible code changes whenever it changes a Rust or WGSL file.
    pub fn apply_code(&self, path: &str, text: &str) -> Option<(String, bool)> {
        let data_as_code = any_match(&self.data_as_code, path);
        let rules: Vec<&ScrubRule> = self
            .rules
            .iter()
            .filter(|r| {
                let applies = if data_as_code && !r.whole_file {
                    r.code
                } else {
                    r.paths.is_empty() || any_match(&r.paths, path)
                };
                applies && !any_match(&r.skip, path)
            })
            .collect();
        if rules.is_empty() {
            return None;
        }
        if data_as_code {
            let mut out = text.to_string();
            for r in &rules {
                if r.re.is_match(&out) {
                    out = r.re.replace_all(&out, r.replace.as_str()).into_owned();
                }
            }
            return (out != text).then_some((out, false));
        }
        let code_file = is_comment_scrubbed(path);
        let mut out = text.to_owned();
        let mut code_changed = false;
        let mut pending = Vec::new();
        for rule in rules {
            if !rule.whole_file {
                pending.push(rule);
                continue;
            }
            let (rewritten, changed) = apply_line_rules(&out, code_file, &pending);
            out = rewritten;
            code_changed |= changed;
            pending.clear();
            let rewritten = rule.re.replace_all(&out, rule.replace.as_str()).into_owned();
            code_changed |= code_file && rewritten != out;
            out = rewritten;
        }
        let (rewritten, changed) = apply_line_rules(&out, code_file, &pending);
        out = rewritten;
        code_changed |= changed;
        (out != text).then_some((out, code_changed))
    }
}

fn apply_line_rules(text: &str, code_file: bool, rules: &[&ScrubRule]) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut code_changed = false;
    for line in text.split_inclusive('\n') {
        let comment = !code_file || line.trim_start().starts_with("//");
        let mut rewritten = line.to_string();
        for rule in rules {
            if (comment || rule.code) && rule.re.is_match(&rewritten) {
                rewritten = rule
                    .re
                    .replace_all(&rewritten, rule.replace.as_str())
                    .into_owned();
            }
        }
        code_changed |= code_file && !comment && rewritten != line;
        out.push_str(&rewritten);
    }
    (out, code_changed)
}

/// Remove the jobs of a workflow whose `runs-on` names a self-hosted runner. Returns the new text
/// (None when no job is left) and the removed job ids.
pub fn drop_self_hosted(text: &str) -> (Option<String>, Vec<String>) {
    let w = public_workflow(text, &[], &[]);
    (w.text, w.dropped)
}

/// What [`public_workflow`] made of one workflow file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicWorkflow {
    /// The new text (None when no job is left).
    pub text: Option<String>,
    /// Job ids removed (self-hosted after the rewrite, or listed in `drop`).
    pub dropped: Vec<String>,
    /// Job ids whose self-hosted `runs-on` became a GitHub-hosted label.
    pub hosted: Vec<String>,
}

/// The `jobs:` section of a workflow's lines: its line, the line after the section, and each
/// job header's line.
fn job_blocks(lines: &[&str]) -> Option<(usize, usize, Vec<usize>)> {
    let jobs_at = lines.iter().position(|l| yaml_code(l).trim_end() == "jobs:")?;
    let job_header = |l: &str| {
        l.starts_with("  ")
            && !l.starts_with("   ")
            && !l.trim_start().starts_with('#')
            && yaml_code(l).trim_end().ends_with(':')
            && !yaml_code(l).trim().contains(' ')
    };
    let mut end = lines.len();
    for (i, l) in lines.iter().enumerate().skip(jobs_at + 1) {
        if !l.trim().is_empty() && !l.starts_with(' ') && !l.starts_with('#') {
            end = i;
            break;
        }
    }
    let starts = (jobs_at + 1..end).filter(|&i| job_header(lines[i])).collect();
    Some((jobs_at, end, starts))
}

fn job_id(header: &str) -> String {
    yaml_code(header).trim().trim_end_matches(':').to_string()
}

/// The public form of a workflow: each job whose `runs-on` label set is one of `runners`'
/// self-hosted sets gets that entry's GitHub-hosted label instead; then the jobs named in `drop`
/// and every job that still names a self-hosted runner are removed.
pub fn public_workflow(text: &str, runners: &[HostedRunner], drop: &[&str]) -> PublicWorkflow {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some((jobs_at, end, starts)) = job_blocks(&lines) else {
        return PublicWorkflow {
            text: Some(text.to_string()),
            ..Default::default()
        };
    };
    let mut out: Vec<String> = lines[..=jobs_at].iter().map(|l| l.to_string()).collect();
    out.extend(
        lines[jobs_at + 1..starts.first().copied().unwrap_or(end)]
            .iter()
            .map(|l| l.to_string()),
    );
    let mut w = PublicWorkflow::default();
    let mut kept = 0;
    for (n, &start) in starts.iter().enumerate() {
        let stop = starts.get(n + 1).copied().unwrap_or(end);
        let id = job_id(lines[start]);
        if drop.contains(&id.as_str()) {
            w.dropped.push(id);
            continue;
        }
        let block: Vec<String> = match rewrite_runs_on(&lines[start..stop], runners) {
            Some(b) => {
                w.hosted.push(id.clone());
                b
            }
            None => lines[start..stop].iter().map(|l| l.to_string()).collect(),
        };
        let refs: Vec<&str> = block.iter().map(String::as_str).collect();
        if runs_on_self_hosted(&refs) {
            w.hosted.retain(|h| h != &id);
            w.dropped.push(id);
        } else {
            kept += 1;
            out.extend(block);
        }
    }
    out.extend(lines[end..].iter().map(|l| l.to_string()));
    if kept > 0 || starts.is_empty() {
        w.text = Some(out.concat());
    }
    w
}

/// One YAML label without its quotes.
fn unquote(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')))
        .unwrap_or(s)
}

/// The labels of a flow list (`[a, "b"]`), or None when the value is not one.
fn flow_list(value: &str) -> Option<Vec<String>> {
    let inner = value.trim().strip_prefix('[')?.strip_suffix(']')?;
    Some(
        inner
            .split(',')
            .map(|l| unquote(l).to_string())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

/// The `runs-on` of one job's lines, as written: the key's line, the line after its value, and
/// the literal labels (None for a mapping or an expression).
fn runs_on_labels(block: &[&str]) -> Option<(usize, usize, Option<Vec<String>>)> {
    let indent = |l: &str| l.len() - l.trim_start().len();
    let (at, value) = block.iter().enumerate().find_map(|(i, l)| {
        yaml_code(l)
            .trim_start()
            .strip_prefix("runs-on:")
            .map(|v| (i, v.trim().to_string()))
    })?;
    if !value.is_empty() {
        if value.contains("${{") {
            return Some((at, at + 1, None));
        }
        let labels = flow_list(&value).unwrap_or_else(|| vec![unquote(&value).to_string()]);
        return Some((at, at + 1, Some(labels)));
    }
    let key_indent = indent(yaml_code(block[at]));
    let mut labels = Some(Vec::new());
    let mut stop = at + 1;
    for (i, l) in block.iter().enumerate().skip(at + 1) {
        let code = yaml_code(l);
        if code.trim().is_empty() {
            continue;
        }
        if indent(l) <= key_indent {
            break;
        }
        match (code.trim().strip_prefix("- "), labels.as_mut()) {
            (Some(item), Some(list)) => list.push(unquote(item).to_string()),
            // A mapping (`group:`, `labels:`): its whole indented region is the value.
            _ => labels = None,
        }
        stop = i + 1;
    }
    Some((at, stop, labels))
}

/// One job's lines with a self-hosted `runs-on` list replaced by its hosted label, or None when
/// no `runners` entry matches.
fn rewrite_runs_on(block: &[&str], runners: &[HostedRunner]) -> Option<Vec<String>> {
    let (at, stop, Some(labels)) = runs_on_labels(block)? else {
        return None;
    };
    let set = |v: &[String]| v.iter().map(|l| l.to_ascii_lowercase()).collect::<BTreeSet<_>>();
    let have = set(&labels);
    let runner = runners.iter().find(|r| set(&r.self_hosted) == have)?;
    let key = block[at];
    let lead = &key[..key.len() - key.trim_start().len()];
    let mut out: Vec<String> = block[..at].iter().map(|l| l.to_string()).collect();
    out.push(format!("{lead}runs-on: {}\n", runner.hosted));
    out.extend(block[stop..].iter().map(|l| l.to_string()));
    Some(out)
}

/// Whether a `runs-on` label is one of GitHub's hosted runner images (`ubuntu-24.04`,
/// `ubuntu-latest`, `ubuntu-24.04-arm`, `windows-2025`, `windows-11-arm`, `macos-15`,
/// `macos-14-xlarge`, ...). Larger runners with organization-defined names are not accepted: a
/// custom label cannot be told from a self-hosted one.
pub fn is_github_hosted_label(label: &str) -> bool {
    static HOSTED: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    HOSTED
        .get_or_init(|| {
            Regex::new(
                r"^(?:ubuntu-(?:latest|slim|\d{2}\.\d{2})(?:-arm)?|windows-(?:latest|\d{4}|11-arm)|macos-(?:latest|\d{2})(?:-intel|-large|-xlarge)?)$",
            )
            .expect("constant regex")
        })
        .is_match(label)
}

/// Every `runs-on` of a workflow that is not plainly GitHub-hosted, as (1-based line, detail):
/// a label outside [`is_github_hosted_label`] in the scalar, a flow or block list, a mapping's
/// `labels` or a matrix value the expression reads; a runner `group`; an expression with no
/// literal labels to check. Fail closed: what the reader cannot resolve is a finding.
pub fn non_hosted_runners(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some((_, end, starts)) = job_blocks(&lines) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let stop = starts.get(n + 1).copied().unwrap_or(end);
        let block = &lines[start..stop];
        let id = job_id(lines[start]);
        let Some((at, value_end, labels)) = runs_on_labels(block) else {
            continue;
        };
        let line = start + at + 1;
        let mut bad = |detail: String| found.push((line, format!("job `{id}`: {detail}")));
        let labels = match labels {
            Some(l) => l,
            None => match runner_values(block, at, value_end) {
                Ok(l) => l,
                Err(why) => {
                    bad(why);
                    continue;
                }
            },
        };
        if labels.is_empty() {
            bad("runs-on names no label".to_string());
        }
        let private: Vec<String> = labels
            .iter()
            .filter(|l| !is_github_hosted_label(l))
            .map(|l| format!("`{l}`"))
            .collect();
        if !private.is_empty() {
            bad(format!(
                "runs-on {} is not a GitHub-hosted runner label",
                private.join(", ")
            ));
        }
    }
    found
}

/// The labels a `runs-on` mapping or expression can take: a mapping's `labels` (a `group` is a
/// finding), the literal strings of an expression and the values of each `matrix.KEY` it reads.
fn runner_values(block: &[&str], at: usize, value_end: usize) -> std::result::Result<Vec<String>, String> {
    let value = yaml_code(block[at])
        .trim_start()
        .strip_prefix("runs-on:")
        .unwrap_or_default()
        .trim()
        .to_string();
    if value.is_empty() {
        // A mapping: `group:` and/or `labels:`.
        let mut labels = Vec::new();
        let nested = &block[at + 1..value_end];
        for (i, l) in nested.iter().enumerate() {
            let code = yaml_code(l).trim();
            if let Some(g) = code.strip_prefix("group:") {
                return Err(format!(
                    "runs-on group `{}` (GitHub-hosted labels only)",
                    unquote(g)
                ));
            }
            if let Some(v) = code.strip_prefix("labels:") {
                let v = v.trim();
                if v.is_empty() {
                    labels.extend(list_items(&nested[i + 1..]));
                } else {
                    labels.extend(flow_list(v).unwrap_or_else(|| vec![unquote(v).to_string()]));
                }
            }
        }
        return Ok(labels);
    }
    let mut labels = Vec::new();
    let strings = Regex::new(r#""([^"]*)"|'([^']*)'"#).expect("constant regex");
    for c in strings.captures_iter(&value) {
        let s = c
            .get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str())
            .unwrap_or_default();
        match flow_list(s) {
            Some(list) => labels.extend(list),
            None if s.contains('"') => labels.extend(
                strings
                    .captures_iter(s)
                    .filter_map(|c| c.get(1).map(|m| m.as_str().to_string())),
            ),
            None => labels.push(s.to_string()),
        }
    }
    let keys = Regex::new(r"matrix\.([A-Za-z0-9_-]+)").expect("constant regex");
    let mut any_key = false;
    for k in keys.captures_iter(&value) {
        any_key = true;
        let key = &k[1];
        let mut values = Vec::new();
        for (i, l) in block.iter().enumerate() {
            let code = yaml_code(l).trim();
            let code = code.strip_prefix("- ").unwrap_or(code);
            let Some(v) = code.strip_prefix(&format!("{key}:")) else {
                continue;
            };
            let v = v.trim();
            if v.is_empty() {
                values.extend(list_items(&block[i + 1..]));
            } else {
                values.extend(flow_list(v).unwrap_or_else(|| vec![unquote(v).to_string()]));
            }
        }
        if values.is_empty() {
            return Err(format!("runs-on `{value}`: the job sets no `{key}` matrix value"));
        }
        labels.extend(values);
    }
    let other = Regex::new(r"\b(?:inputs|vars|env|needs|github|steps|secrets)\.").expect("constant regex");
    if other.is_match(&value) && labels.is_empty() {
        return Err(format!("runs-on `{value}` reads a value the export cannot check"));
    }
    if labels.is_empty() && !any_key {
        return Err(format!("runs-on `{value}` has no literal label"));
    }
    Ok(labels)
}

/// The `- item` lines that follow a key (until a line that is not a list item).
fn list_items(lines: &[&str]) -> Vec<String> {
    let mut items = Vec::new();
    for l in lines {
        let code = yaml_code(l).trim();
        if code.is_empty() {
            continue;
        }
        match code.strip_prefix("- ") {
            Some(item) => items.push(unquote(item).to_string()),
            None => break,
        }
    }
    items
}

/// A YAML line without its `#` comment (a `#` at the start or after a space; quoted `#` is rare
/// enough in workflow keys and labels to ignore).
fn yaml_code(line: &str) -> &str {
    let line = line.trim_end_matches(['\n', '\r']);
    if line.trim_start().starts_with('#') {
        return "";
    }
    match line.find(" #") {
        Some(i) => &line[..i],
        None => line,
    }
}

/// Whether one job's lines name a self-hosted runner in `runs-on`: the inline scalar or flow list
/// (`runs-on: [self-hosted, Linux]`), the block list (`runs-on:` then `- self-hosted` lines) or
/// the block mapping (`labels:` under `runs-on:`) on the lines indented under the key (RF-046).
/// A `runs-on` expression (`${{ matrix.os }}`) counts when the job names `self-hosted` anywhere
/// outside a comment (in its matrix), so a job that may land on a private runner is dropped.
fn runs_on_self_hosted(block: &[&str]) -> bool {
    let indent = |l: &str| l.len() - l.trim_start().len();
    for (i, line) in block.iter().enumerate() {
        let code = yaml_code(line);
        let Some(value) = code.trim_start().strip_prefix("runs-on:") else {
            continue;
        };
        if value.contains("self-hosted") {
            return true;
        }
        if value.contains("${{") {
            return block.iter().any(|l| yaml_code(l).contains("self-hosted"));
        }
        if value.trim().is_empty() {
            let key_indent = indent(code);
            let nested = block[i + 1..]
                .iter()
                .take_while(|l| yaml_code(l).trim().is_empty() || indent(l) > key_indent);
            for l in nested {
                if yaml_code(l).contains("self-hosted") {
                    return true;
                }
            }
        }
    }
    false
}

/// One tracked file at a revision.
#[derive(Debug, Clone)]
struct Entry {
    mode: String,
    sha: String,
    path: String,
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn tree(repo: &Path, rev: &str) -> Result<Vec<Entry>> {
    let raw = git(repo, &["ls-tree", "-r", "-z", "--full-tree", rev])?;
    let mut entries = Vec::new();
    for rec in raw.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let rec = std::str::from_utf8(rec).context("non-UTF-8 path in the tree")?;
        let (meta, path) = rec.split_once('\t').context("ls-tree record without a tab")?;
        let mut parts = meta.split(' ');
        let (Some(mode), Some(kind), Some(sha)) = (parts.next(), parts.next(), parts.next()) else {
            bail!("ls-tree record `{meta}`");
        };
        if kind != "blob" {
            // Submodules (`commit`) are not part of a snapshot.
            continue;
        }
        entries.push(Entry {
            mode: mode.to_string(),
            sha: sha.to_string(),
            path: path.to_string(),
        });
    }
    Ok(entries)
}

/// Reads blobs through one `git cat-file --batch` process.
struct Blobs {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Blobs {
    fn new(repo: &Path) -> Result<Self> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("start git cat-file --batch")?;
        let out = BufReader::new(child.stdout.take().context("cat-file stdout")?);
        Ok(Self { child, out })
    }

    fn read(&mut self, sha: &str) -> Result<Vec<u8>> {
        let stdin = self.child.stdin.as_mut().context("cat-file stdin")?;
        writeln!(stdin, "{sha}")?;
        stdin.flush()?;
        let mut header = String::new();
        self.out.read_line(&mut header)?;
        let size: usize = header
            .split_whitespace()
            .nth(2)
            .and_then(|s| s.parse().ok())
            .with_context(|| format!("cat-file header `{}`", header.trim()))?;
        let mut data = vec![0; size];
        self.out.read_exact(&mut data)?;
        let mut nl = [0u8; 1];
        self.out.read_exact(&mut nl)?;
        Ok(data)
    }
}

impl Drop for Blobs {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn write_file(out: &Path, rel: &str, data: &[u8], mode: &str) -> Result<()> {
    let dest = out.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    #[cfg(unix)]
    if mode == "120000" {
        let target = std::str::from_utf8(data).context("symlink target")?;
        std::os::unix::fs::symlink(target, &dest).with_context(|| format!("symlink {}", dest.display()))?;
        return Ok(());
    }
    fs::write(&dest, data).with_context(|| format!("write {}", dest.display()))?;
    #[cfg(unix)]
    if mode == "100755" {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// One working-tree file as git would record it: a symlink as mode `120000` with its target as
/// the data (never followed), a file with any executable bit as `100755`, any other file as
/// `100644`. Hosts without unix modes record every regular file as `100644`.
pub(crate) fn worktree_file(path: &Path) -> Result<(Vec<u8>, &'static str)> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).with_context(|| format!("read link {}", path.display()))?;
        let target = target
            .to_str()
            .with_context(|| format!("non-UTF-8 link target in {}", path.display()))?
            .replace('\\', "/");
        return Ok((target.into_bytes(), "120000"));
    }
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Ok((data, "100755"));
        }
    }
    Ok((data, "100644"))
}

/// Export `rev` of `repo` into `out` under `manifest`.
///
/// # Errors
/// Missing or invalid publication policy, a nonempty output directory, or a Git/filesystem error.
pub fn export(repo: &Path, rev: &str, out: &Path, manifest: &Manifest) -> Result<ExportSummary> {
    crate::partner_names::require_list()?;
    export_checked(repo, rev, out, manifest)
}

fn export_checked(repo: &Path, rev: &str, out: &Path, manifest: &Manifest) -> Result<ExportSummary> {
    if out.exists() && fs::read_dir(out)?.next().is_some() {
        bail!("{} exists and is not empty", out.display());
    }
    fs::create_dir_all(out)?;
    let exclude = globs(&manifest.exclude)?;
    let keep = globs(&manifest.keep)?;
    let hex_fixture = globs(&manifest.hex_fixture)?;
    let jobs = globs(&manifest.drop_self_hosted_jobs)?;
    let scrubber = Scrubber::new(manifest)?;
    let renamer = Renamer::new(manifest)?;
    // Export path -> tracked path, so two files renamed onto one path fail the export.
    let mut sources: HashMap<String, String> = HashMap::new();
    let overlay_dirs: Vec<(String, String)> = manifest
        .overlay
        .iter()
        .map(|o| {
            let to = o.to.trim_matches('/');
            (
                format!("{}/", o.from.trim_end_matches('/')),
                if to.is_empty() {
                    String::new()
                } else {
                    format!("{to}/")
                },
            )
        })
        .collect();
    let mut blobs = Blobs::new(repo)?;
    let mut summary = ExportSummary::default();
    let mut written: BTreeMap<String, (Vec<u8>, String)> = BTreeMap::new();
    let mut overlays: Vec<Vec<(String, Entry)>> = vec![Vec::new(); overlay_dirs.len()];
    let mut reformat: Vec<String> = Vec::new();
    // BLAKE3 hex of each file a scrub changed, before the change (its `.provenance` sidecar pins it).
    let mut scrubbed_from: HashMap<String, String> = HashMap::new();
    // Markdown before the scrub, keyed by export path, so a heading slug can be paired with the
    // slug of the same heading after the scrub (ADR-15637).
    let mut markdown_before: HashMap<String, String> = HashMap::new();
    // The excluded decision log, when this revision has one: the export writes a heading stub.
    let mut decisions_src: Option<Vec<u8>> = None;
    'entries: for e in tree(repo, rev)? {
        for (n, (from, to)) in overlay_dirs.iter().enumerate() {
            if let Some(rel) = e.path.strip_prefix(from.as_str()) {
                let dest = format!("{to}{rel}");
                if manifest.overlay[n].keep_source {
                    overlays[n].push((dest, e.clone()));
                    break;
                }
                overlays[n].push((dest, e));
                continue 'entries;
            }
        }
        if any_match(&exclude, &e.path) && !any_match(&keep, &e.path) {
            if e.path == "docs/decisions.md" && e.mode != "120000" {
                decisions_src = Some(blobs.read(&e.sha)?);
            }
            summary.excluded += 1;
            continue;
        }
        let mut dest = renamer.apply(&e.path);
        let encode_hex = e.mode != "120000" && any_match(&hex_fixture, &e.path);
        if encode_hex {
            dest.push_str(".hex");
        }
        if let Some(other) = sources.insert(dest.clone(), e.path.clone()) {
            bail!("rename: `{other}` and `{}` both export as `{dest}`", e.path);
        }
        if dest != e.path {
            summary.renamed += 1;
        }
        let mut data = blobs.read(&e.sha)?;
        if encode_hex {
            data = hex_fixture_bytes(&data).into_bytes();
        }
        if e.mode != "120000"
            && !is_text(&data)
            && let Some(bytes) = scrubber.apply_binary(&e.path, &data)?
        {
            summary.scrubbed += 1;
            scrubbed_from.insert(dest.clone(), blake3::hash(&data).to_hex().to_string());
            data = bytes;
        }
        if e.mode != "120000" && is_text(&data) {
            let text = String::from_utf8_lossy(&data).into_owned();
            if dest.ends_with(".md") {
                markdown_before.insert(dest.clone(), text.clone());
            }
            let mut text = match scrubber.apply_code(&e.path, &text) {
                Some((t, code_changed)) => {
                    summary.scrubbed += 1;
                    scrubbed_from.insert(dest.clone(), blake3::hash(&data).to_hex().to_string());
                    if code_changed && dest.ends_with(".rs") {
                        reformat.push(dest.clone());
                    }
                    t
                }
                None => text,
            };
            let drop: Vec<&str> = manifest
                .drop_jobs
                .iter()
                .filter_map(|d| d.strip_prefix(e.path.as_str())?.strip_prefix(':'))
                .collect();
            if any_match(&jobs, &e.path) || !drop.is_empty() {
                let w = public_workflow(&text, &manifest.hosted_runner, &drop);
                for d in &drop {
                    if !w.dropped.iter().any(|j| j == d) {
                        bail!("drop_jobs entry `{}:{d}` names no job of that workflow", e.path);
                    }
                }
                summary
                    .dropped_jobs
                    .extend(w.dropped.iter().map(|j| format!("{}:{j}", e.path)));
                summary
                    .hosted_jobs
                    .extend(w.hosted.iter().map(|j| format!("{}:{j}", e.path)));
                match w.text {
                    Some(t) => text = t,
                    None => {
                        summary.excluded += 1;
                        continue;
                    }
                }
            }
            data = text.into_bytes();
        }
        written.insert(dest, (data, e.mode));
    }
    // Overlay files are scrubbed like any other (a generated `llms-full.txt` mirrors the book),
    // whether they come from the revision or, below, from the working tree (RF-044).
    let mut scrub_overlay = |rel: &str, mut data: Vec<u8>, mode: &str| {
        if mode != "120000" && is_text(&data) {
            let text = String::from_utf8_lossy(&data).into_owned();
            if rel.ends_with(".md") {
                markdown_before.insert(rel.to_string(), text.clone());
            }
            if let Some(t) = scrubber.apply(rel, &text) {
                summary.scrubbed += 1;
                data = t.into_bytes();
            }
        }
        data
    };
    let mut overlay_from_worktree = false;
    if overlays.iter().all(Vec::is_empty) {
        // A revision from before the overlays existed: take them from the working tree, with the
        // modes git would record (symlinks stay links, executables keep their bit; RF-045).
        for (from, to) in &overlay_dirs {
            let dir = repo.join(from.trim_end_matches('/'));
            if dir.is_dir() {
                overlay_from_worktree = true;
                for rel in walk(&dir)? {
                    let (data, mode) =
                        worktree_file(&dir.join(&rel)).with_context(|| format!("read overlay {rel}"))?;
                    let dest = renamer.apply(&format!("{to}{rel}"));
                    let data = scrub_overlay(&dest, data, mode);
                    written.insert(dest, (data, mode.to_string()));
                }
            }
        }
    }
    // In manifest order: a later overlay replaces an earlier one's file.
    for list in overlays {
        for (rel, e) in list {
            let rel = renamer.apply(&rel);
            let data = scrub_overlay(&rel, blobs.read(&e.sha)?, &e.mode);
            written.insert(rel, (data, e.mode));
        }
    }
    summary.overlay_from_worktree = overlay_from_worktree;
    if let Some(src) = decisions_src
        && !written.contains_key("docs/decisions.md")
    {
        let stub = public_decisions_stub(&String::from_utf8_lossy(&src));
        let stub = scrubber.apply("docs/decisions.md", &stub).unwrap_or(stub);
        written.insert(
            "docs/decisions.md".to_string(),
            (stub.into_bytes(), "100644".to_string()),
        );
    }
    reconcile_markdown_anchors(&mut written, &markdown_before, &mut scrubbed_from);
    repin_provenance(&mut written, &scrubbed_from);
    // The public docs job runs `mdbook build`, which refuses a summary that links a page twice.
    if let Some((data, _)) = written.get("book/SUMMARY.md") {
        let duplicates = crate::book::summary_duplicate_errors(&String::from_utf8_lossy(data));
        if !duplicates.is_empty() {
            bail!("the exported book/SUMMARY.md: {}", duplicates.join("; "));
        }
    }
    for (rel, (data, mode)) in &written {
        write_file(out, rel, data, mode)?;
        summary.files += 1;
    }
    // A code scrub can shorten a line enough for rustfmt to join it with the next one, and the
    // public CI runs `cargo fmt --check` on the snapshot (v0.7.2's was red on exactly that).
    reformat.retain(|rel| written.get(rel).is_some_and(|(_, mode)| mode != "120000"));
    rustfmt_files(out, &reformat)?;
    summary.formatted = reformat.len();
    for dir in &manifest.regenerate_llms_txt {
        let dir = out.join(dir);
        if !dir.join(crate::llms_txt::LLMS_TXT).is_file() {
            continue;
        }
        let problems = crate::llms_txt::check_or_write(out, &dir, false)
            .with_context(|| format!("regenerate the llms files in {}", dir.display()))?;
        if !problems.is_empty() {
            bail!(
                "regenerate the llms files in {}: {}",
                dir.display(),
                problems.join("; ")
            );
        }
    }
    for rel in written.keys() {
        summary.bytes += fs::symlink_metadata(out.join(rel))
            .map(|m| m.len())
            .unwrap_or_default();
    }
    refuse_game_names(out)?;
    Ok(summary)
}

/// Encode fixture bytes without interpreting or changing their wire format.
#[must_use]
pub fn hex_fixture_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 3);
    for (i, byte) in bytes.iter().enumerate() {
        let _ = write!(
            text,
            "{byte:02x}{}",
            if (i + 1).is_multiple_of(16) { '\n' } else { ' ' }
        );
    }
    text
}

/// The last step of [`export`]: scan what was written, and remove it all when a game name is in it,
/// so an export that names a partner game is never left on disk to be published (ADR-14227).
/// `out` was empty or absent when the export started, so only the export's own files are removed.
fn refuse_game_names(out: &Path) -> Result<()> {
    let hits = crate::partner_names::public_scan_dir(out)?;
    if hits.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = hits.iter().map(crate::partner_names::public_hit_line).collect();
    fs::remove_dir_all(out).with_context(|| format!("remove the refused export {}", out.display()))?;
    bail!(
        "{}\nthe export had {} game-name hit(s) and was removed; reword the source, or exclude or \
         scrub the file in {MANIFEST_PATH}",
        list.join("\n"),
        list.len()
    );
}

/// A `<file>.provenance` sidecar pins its file's bytes (`blake3 = <hex>`, checked by `notices
/// --check`). When a scrub changed the file, the export's sidecar pins the exported bytes instead
/// (ADR-11157): the prose rewrite of a third-party fixture would otherwise fail the public check.
/// Only the digest of the file before the scrub is replaced, so a stale pin stays stale.
fn repin_provenance(
    written: &mut BTreeMap<String, (Vec<u8>, String)>,
    scrubbed_from: &HashMap<String, String>,
) {
    let mut updates = Vec::new();
    for (rel, (data, _)) in written.iter() {
        let Some(file) = rel.strip_suffix(".provenance") else {
            continue;
        };
        let (Some(before), Some((now, _))) = (scrubbed_from.get(file), written.get(file)) else {
            continue;
        };
        let text = String::from_utf8_lossy(data);
        let old = format!("blake3 = {before}");
        if text.contains(&old) {
            let new = format!("blake3 = {}", blake3::hash(now).to_hex());
            updates.push((rel.clone(), text.replace(&old, &new).into_bytes()));
        }
    }
    for (rel, data) in updates {
        if let Some(entry) = written.get_mut(&rel) {
            entry.0 = data;
        }
    }
}

/// Heading-only stand-in for an excluded `docs/decisions.md` (ADR-15637).
///
/// One `## ADR-<n>` line per source heading, titles and decision text left out. A citation check
/// reads the number, and the feature catalog only needs the file to exist. Titles stay out so a
/// process heading cannot carry a private name into the export.
fn public_decisions_stub(source: &str) -> String {
    let mut out = String::from(
        "# Architecture decision records\n\n\
         The public tree lists the ADR numbers the documentation cites. \
         The decision text is not part of this tree.\n\n",
    );
    for line in source.lines() {
        let Some(rest) = line.strip_prefix("## ") else {
            continue;
        };
        let Some(after) = rest.strip_prefix("ADR-") else {
            continue;
        };
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            continue;
        }
        out.push_str("## ADR-");
        out.push_str(&after[..digits]);
        out.push('\n');
    }
    out
}

/// Slugs of one markdown file before and after a scrub.
struct HeadingSlugs {
    /// Slugs that occur once in the scrubbed file.
    unique_new: BTreeSet<String>,
    /// A unique pre-scrub slug mapped to that heading's unique post-scrub slug.
    old_to_new: BTreeMap<String, String>,
}

fn heading_slug_map(original: &str, current: &str) -> HeadingSlugs {
    let old_list = crate::book::markdown_heading_slugs(original);
    let new_list = crate::book::markdown_heading_slugs(current);
    let mut old_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for slug in &old_list {
        *old_counts.entry(slug).or_insert(0) += 1;
    }
    let mut new_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for slug in &new_list {
        *new_counts.entry(slug).or_insert(0) += 1;
    }
    let unique_new = new_counts
        .iter()
        .filter(|(_, n)| **n == 1)
        .map(|(slug, _)| (*slug).to_string())
        .collect();
    let mut old_to_new = BTreeMap::new();
    if old_list.len() == new_list.len() {
        for (old, new) in old_list.iter().zip(&new_list) {
            if old != new
                && old_counts.get(old.as_str()) == Some(&1)
                && new_counts.get(new.as_str()) == Some(&1)
            {
                old_to_new.insert(old.clone(), new.clone());
            }
        }
    }
    HeadingSlugs {
        unique_new,
        old_to_new,
    }
}

/// The fragment book-check would accept, when `fragment` is not already that slug.
fn reconciled_fragment(fragment: &str, slugs: &HeadingSlugs) -> Option<String> {
    if fragment.is_empty() || slugs.unique_new.contains(fragment) {
        return None;
    }
    if fragment.chars().any(char::is_whitespace) {
        let slug = crate::manual::slug(fragment);
        if slugs.unique_new.contains(&slug) {
            return Some(slug);
        }
    }
    if let Some(new) = slugs.old_to_new.get(fragment) {
        return Some(new.clone());
    }
    let folded = crate::manual::slug(fragment);
    if folded != fragment
        && let Some(new) = slugs.old_to_new.get(&folded)
    {
        return Some(new.clone());
    }
    None
}

fn link_target_external(target: &str) -> bool {
    let path = target.split_once('#').map_or(target, |(path, _)| path);
    path.starts_with("http://")
        || path.starts_with("https://")
        || path.starts_with("mailto:")
        || path.contains("://")
}

/// `from_rel`'s link path, collapsed, or None when it climbs out of the tree.
fn join_repo_path(from_rel: &str, path_part: &str) -> Option<String> {
    if path_part.is_empty() {
        return Some(from_rel.to_string());
    }
    let dir = from_rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let joined = if dir.is_empty() {
        path_part.to_string()
    } else {
        format!("{dir}/{path_part}")
    };
    let mut parts = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn rewrite_link_target(
    from_rel: &str,
    target: &str,
    slugs: &HashMap<String, HeadingSlugs>,
) -> Option<String> {
    let trimmed = target.trim();
    if trimmed.is_empty() || link_target_external(trimmed) {
        return None;
    }
    let (path_part, fragment) = trimmed.split_once('#')?;
    let path_part = path_part.trim();
    let fragment = fragment.trim();
    let dest = join_repo_path(from_rel, path_part)?;
    let map = slugs.get(&dest)?;
    let new_fragment = reconciled_fragment(fragment, map)?;
    Some(format!("{path_part}#{new_fragment}"))
}

/// Replace `](…)` targets. `map` returns the new target, or None to leave the link.
fn map_markdown_link_targets(text: &str, mut map: impl FnMut(&str) -> Option<String>) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b']' && bytes[i + 1] == b'(' {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b')' {
                end += 1;
            }
            if end < bytes.len()
                && let Some(new_target) = map(&text[start..end])
            {
                out.push_str(&text[copied..start]);
                out.push_str(&new_target);
                copied = end;
            }
            i = end;
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    out
}

/// Rewrite markdown fragments a scrub left pointing at a heading's old slug (ADR-15637).
///
/// A scrub can insert spaces into a fragment, or change a heading's words while a hyphenated
/// fragment stays on the old slug. The slug book-check uses is derived from the rewritten
/// heading and has no spaces. A fragment that already names one heading is left alone.
fn reconcile_markdown_anchors(
    written: &mut BTreeMap<String, (Vec<u8>, String)>,
    originals: &HashMap<String, String>,
    scrubbed_from: &mut HashMap<String, String>,
) {
    let mut slugs = HashMap::new();
    for (rel, (data, mode)) in written.iter() {
        if mode == "120000" || !rel.ends_with(".md") {
            continue;
        }
        let Ok(current) = std::str::from_utf8(data) else {
            continue;
        };
        let original = originals.get(rel).map(String::as_str).unwrap_or(current);
        slugs.insert(rel.clone(), heading_slug_map(original, current));
    }
    let mut updates = Vec::new();
    for (rel, (data, mode)) in written.iter() {
        if mode == "120000" || !rel.ends_with(".md") {
            continue;
        }
        let Ok(current) = std::str::from_utf8(data) else {
            continue;
        };
        let rewritten = map_markdown_link_targets(current, |target| rewrite_link_target(rel, target, &slugs));
        if rewritten != current {
            updates.push((rel.clone(), rewritten.into_bytes()));
        }
    }
    for (rel, data) in updates {
        if let Some(entry) = written.get_mut(&rel) {
            if !scrubbed_from.contains_key(&rel) {
                scrubbed_from.insert(rel.clone(), blake3::hash(&entry.0).to_hex().to_string());
            }
            entry.0 = data;
        }
    }
}

/// Run rustfmt (edition 2024, the snapshot's own `rustfmt.toml` when it has one) on files of an
/// export, in place.
fn rustfmt_files(out: &Path, files: &[String]) -> Result<()> {
    for chunk in files.chunks(64) {
        let status = Command::new("rustfmt")
            .current_dir(out)
            .args(["--edition", "2024"])
            .args(chunk)
            .status()
            .context("run rustfmt on the code-scrubbed Rust files (is rustfmt installed?)")?;
        if !status.success() {
            bail!("rustfmt failed on the code-scrubbed files {chunk:?}");
        }
    }
    Ok(())
}

/// Run `cargo fmt --all -- --check` in an export that has a `Cargo.toml` (what the public CI's
/// first step runs) and turn each `Diff in FILE:LINE:` into a `rustfmt` hit.
pub fn fmt_hits(root: &Path) -> Result<Vec<Hit>> {
    if !root.join("Cargo.toml").is_file() {
        return Ok(Vec::new());
    }
    let output = Command::new("cargo")
        .current_dir(root)
        .args(["fmt", "--all", "--", "--check"])
        .output()
        .context("run cargo fmt --check in the export")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut prefixes = vec![format!("{}/", root.display())];
    if let Ok(real) = root.canonicalize() {
        prefixes.push(format!("{}/", real.display()));
    }
    let mut hits = Vec::new();
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix("Diff in ") else {
            continue;
        };
        let rest = rest.trim_end_matches(':');
        let (file, at) = rest.rsplit_once(':').unwrap_or((rest, "0"));
        let file = prefixes
            .iter()
            .find_map(|p| file.strip_prefix(p.as_str()))
            .unwrap_or(file)
            .replace('\\', "/");
        hits.push(Hit {
            path: file,
            line: at.parse().unwrap_or(0),
            rule: "rustfmt".to_string(),
            detail: "not rustfmt-formatted (run the export again: a scrub changed a code line)".to_string(),
        });
    }
    if !output.status.success() && hits.is_empty() {
        let err = String::from_utf8_lossy(&output.stderr);
        hits.push(Hit {
            path: "Cargo.toml".to_string(),
            line: 0,
            rule: "rustfmt".to_string(),
            detail: format!(
                "cargo fmt --check failed: {}",
                err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no output")
            ),
        });
    }
    hits.sort();
    hits.dedup();
    Ok(hits)
}

/// BLAKE3 hex of a string.
pub fn digest(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex().to_string()
}

/// The lowercase alphanumeric words of a line.
pub fn words(line: &str) -> Vec<String> {
    line.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The `[[hashed]]` entries for `term`: its words spaced, and joined into one word when it has several.
pub fn hashed_entries(label: &str, term: &str) -> Vec<Hashed> {
    let w = words(term);
    let mut out = Vec::new();
    if w.is_empty() {
        return out;
    }
    out.push(Hashed {
        label: label.to_string(),
        words: w.len(),
        first: digest(&w[0]),
        blake3: digest(&w.join(" ")),
    });
    if w.len() > 1 {
        let joined = w.concat();
        out.push(Hashed {
            label: label.to_string(),
            words: 1,
            first: digest(&joined),
            blake3: digest(&joined),
        });
    }
    out
}

struct CompiledRule {
    id: String,
    re: Regex,
    paths: Vec<Glob>,
    skip: Vec<Glob>,
    allow: BTreeSet<String>,
    allow_re: Option<Regex>,
    redact: bool,
}

/// The compiled checks of a manifest.
pub struct Checker {
    rules: Vec<CompiledRule>,
    hashed_first: HashMap<String, Vec<Hashed>>,
    include_re: Regex,
    manifest_dir_re: Regex,
    link_re: Regex,
    include_skip: Vec<Glob>,
    manifest: Manifest,
}

impl Checker {
    /// Compile a manifest's checks.
    pub fn new(manifest: &Manifest) -> Result<Self> {
        if manifest.rule.iter().any(|r| r.id == "partner_name") {
            crate::partner_names::require_list()?;
        }
        let mut rules = Vec::new();
        for r in &manifest.rule {
            rules.push(CompiledRule {
                id: r.id.clone(),
                re: Regex::new(&r.pattern).with_context(|| format!("rule `{}`", r.id))?,
                paths: globs(&r.paths)?,
                skip: globs(&r.skip)?,
                allow: r.allow.iter().cloned().collect(),
                allow_re: match &r.allow_pattern {
                    Some(p) => Some(
                        Regex::new(&format!("^(?:{p})$"))
                            .with_context(|| format!("rule `{}` allow_pattern", r.id))?,
                    ),
                    None => None,
                },
                redact: r.redact,
            });
        }
        let mut hashed_first: HashMap<String, Vec<Hashed>> = HashMap::new();
        for h in &manifest.hashed {
            hashed_first.entry(h.first.clone()).or_default().push(h.clone());
        }
        Ok(Self {
            rules,
            hashed_first,
            include_re: Regex::new(r#"include_(?:str|bytes)!\(\s*"([^"]+)"\s*\)"#)?,
            manifest_dir_re: Regex::new(
                r#"include_(?:str|bytes)!\(\s*concat!\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"]+)"\s*\)\s*\)"#,
            )?,
            link_re: Regex::new(r"\]\(([^)\s#]+)(?:#[^)]*)?\)")?,
            include_skip: globs(&manifest.include_skip)?,
            manifest: manifest.clone(),
        })
    }

    /// Check one text file's content.
    pub fn check_text(&self, path: &str, text: &str, hits: &mut Vec<Hit>) {
        let line_of = |offset: usize| text[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
        for r in &self.rules {
            if (!r.paths.is_empty() && !any_match(&r.paths, path)) || any_match(&r.skip, path) {
                continue;
            }
            if r.id == "partner_name" {
                hits.extend(
                    crate::partner_names::public_text_hits(path, text)
                        .into_iter()
                        .map(|(line, found)| Hit {
                            path: path.to_owned(),
                            line,
                            rule: r.id.clone(),
                            detail: found.text,
                        }),
                );
                continue;
            }
            for m in r.re.find_iter(text) {
                if r.allow.contains(m.as_str()) || r.allow_re.as_ref().is_some_and(|a| a.is_match(m.as_str()))
                {
                    continue;
                }
                let detail = if r.redact {
                    "(redacted)".to_string()
                } else {
                    m.as_str().trim().to_string()
                };
                hits.push(Hit {
                    path: path.to_string(),
                    line: line_of(m.start()),
                    rule: r.id.clone(),
                    detail,
                });
            }
        }
        if !self.hashed_first.is_empty() {
            for (n, line) in text.lines().enumerate() {
                let w = words(line);
                for (i, word) in w.iter().enumerate() {
                    let Some(cands) = self.hashed_first.get(&digest(word)) else {
                        continue;
                    };
                    for h in cands {
                        if i + h.words <= w.len() && digest(&w[i..i + h.words].join(" ")) == h.blake3 {
                            hits.push(Hit {
                                path: path.to_string(),
                                line: n + 1,
                                rule: "hashed_term".to_string(),
                                detail: h.label.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    fn check_includes(&self, root: &Path, path: &str, text: &str, hits: &mut Vec<Hit>) {
        let file = root.join(path);
        let dir = file.parent().unwrap_or(root);
        let crate_dir = dir
            .ancestors()
            .find(|d| d.join("Cargo.toml").is_file())
            .unwrap_or(root);
        let mut check = |offset: usize, target: PathBuf, shown: &str| {
            if !in_code(text, offset) {
                return;
            }
            if !target.exists() {
                let line = text[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
                hits.push(Hit {
                    path: path.to_string(),
                    line,
                    rule: "include_missing".to_string(),
                    detail: format!("`{shown}` is not in the export"),
                });
            }
        };
        for c in self.include_re.captures_iter(text) {
            let (Some(all), Some(rel)) = (c.get(0), c.get(1)) else {
                continue;
            };
            check(all.start(), dir.join(rel.as_str()), rel.as_str());
        }
        for c in self.manifest_dir_re.captures_iter(text) {
            let (Some(all), Some(rel)) = (c.get(0), c.get(1)) else {
                continue;
            };
            check(
                all.start(),
                crate_dir.join(rel.as_str().trim_start_matches('/')),
                rel.as_str(),
            );
        }
    }

    /// Scan an export directory.
    pub fn check_dir(&self, root: &Path) -> Result<Vec<Hit>> {
        let mut hits = Vec::new();
        let max = self.manifest.max_file_bytes.unwrap_or(50 * 1024 * 1024);
        let files = walk(root)?;
        for rel in &files {
            let rel = rel.clone();
            let full = root.join(&rel);
            let meta = fs::symlink_metadata(&full)?;
            if meta.file_type().is_symlink() {
                // A link's target is published text too (a private path or host name in it ships).
                let target = fs::read_link(&full).with_context(|| format!("read link {}", full.display()))?;
                self.check_text(&rel, &target.to_string_lossy(), &mut hits);
                continue;
            }
            if meta.len() > max {
                hits.push(Hit {
                    path: rel.clone(),
                    line: 0,
                    rule: "file_too_large".to_string(),
                    detail: format!("{} bytes (limit {max})", meta.len()),
                });
            }
            let data = fs::read(&full).with_context(|| format!("read {}", full.display()))?;
            if !is_text(&data) {
                continue;
            }
            let text = String::from_utf8_lossy(&data);
            self.check_text(&rel, &text, &mut hits);
            if is_workflow(&rel) {
                for (line, detail) in non_hosted_runners(&text) {
                    hits.push(Hit {
                        path: rel.clone(),
                        line,
                        rule: "self_hosted_runner".to_string(),
                        detail,
                    });
                }
            }
            if rel.ends_with(".rs") && !any_match(&self.include_skip, &rel) {
                self.check_includes(root, &rel, &text, &mut hits);
            }
        }
        if root.join(".gitignore").is_file() {
            for rel in ignored_files(root, &files)? {
                hits.push(Hit {
                    path: rel,
                    line: 0,
                    rule: "ignored_by_gitignore".to_string(),
                    detail: "the snapshot's .gitignore hides this file from `git add`".to_string(),
                });
            }
        }
        for req in &self.manifest.required {
            if !root.join(req).is_file() {
                hits.push(Hit {
                    path: req.clone(),
                    line: 0,
                    rule: "required_missing".to_string(),
                    detail: "required file is missing".to_string(),
                });
            }
        }
        if let Some(marker) = &self.manifest.agents_marker {
            let agents = fs::read_to_string(root.join("AGENTS.md")).unwrap_or_default();
            if !agents.lines().any(|l| l.trim() == marker.trim()) {
                hits.push(Hit {
                    path: "AGENTS.md".to_string(),
                    line: 0,
                    rule: "builder_manual".to_string(),
                    detail: "the root AGENTS.md lacks the user-manual marker line".to_string(),
                });
            }
        }
        for f in &self.manifest.link_check {
            let Ok(text) = fs::read_to_string(root.join(f)) else {
                continue;
            };
            let base = root.join(f);
            let dir = base.parent().unwrap_or(root);
            for (n, line) in text.lines().enumerate() {
                for c in self.link_re.captures_iter(line) {
                    let Some(target) = c.get(1).map(|m| m.as_str()) else {
                        continue;
                    };
                    if target.contains("://") || target.starts_with("mailto:") {
                        continue;
                    }
                    if !dir.join(target).exists() {
                        hits.push(Hit {
                            path: f.clone(),
                            line: n + 1,
                            rule: "link_missing".to_string(),
                            detail: format!("`{target}` is not in the export"),
                        });
                    }
                }
            }
        }
        hits.extend(fmt_hits(root)?);
        hits.sort();
        Ok(hits)
    }
}

/// Whether an export path is a GitHub Actions workflow (the files whose `runs-on` the public
/// repository runs).
pub fn is_workflow(rel: &str) -> bool {
    rel.starts_with(".github/workflows/") && (rel.ends_with(".yml") || rel.ends_with(".yaml"))
}

/// Whether `offset` of a Rust source is code: not inside a `//` comment, a (nested) `/* */` block
/// comment (RF-047), a string or byte-string literal (an `include_str!` written as test data is not
/// an include), a raw string (`r"…"`, `r#"…"#`) or a character literal. A lexer pass from the
/// start of the file to `offset`; lifetimes (`'a`) are told from character literals by the
/// closing quote.
pub fn in_code(text: &str, offset: usize) -> bool {
    let b = text.as_bytes();
    let end = offset.min(b.len());
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < end {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => match b[i..].iter().position(|&c| c == b'\n') {
                Some(n) if i + n < end => i += n + 1,
                _ => return false,
            },
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut depth = 1usize;
                i += 2;
                while depth > 0 {
                    if i >= end {
                        return false;
                    }
                    if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'r' if (i == 0 || !ident(b[i - 1]) || (b[i - 1] == b'b' && (i < 2 || !ident(b[i - 2]))))
                && matches!(b.get(i + 1), Some(b'"' | b'#')) =>
            {
                let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                if b.get(i + 1 + hashes) != Some(&b'"') {
                    // `r#ident` (a raw identifier), not a raw string.
                    i += 1 + hashes;
                    continue;
                }
                let body = i + 2 + hashes;
                let close = (body..b.len()).find(|&j| {
                    b[j] == b'"'
                        && b.get(j + 1..j + 1 + hashes)
                            .is_some_and(|h| h.iter().all(|&c| c == b'#'))
                });
                match close {
                    Some(j) if j + 1 + hashes <= end => i = j + 1 + hashes,
                    _ => return false,
                }
            }
            b'"' => {
                i += 1;
                loop {
                    if i >= end {
                        return false;
                    }
                    match b[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            b'\'' => {
                // `'x'`, `'\n'`, `'\''`, `'\u{1F600}'`, `'é'`; otherwise a lifetime or label.
                let close = if b.get(i + 1) == Some(&b'\\') {
                    (i + 3..b.len().min(i + 13)).find(|&j| b[j] == b'\'')
                } else {
                    let ch = text[i + 1..].chars().next().map_or(1, char::len_utf8);
                    (b.get(i + 1 + ch) == Some(&b'\'')).then_some(i + 1 + ch)
                };
                match close {
                    Some(j) if j < end => i = j + 1,
                    Some(_) => return false,
                    None => i += 1,
                }
            }
            _ => i += 1,
        }
    }
    true
}

/// The files of `root` its own `.gitignore` files ignore (they would be left out of the public
/// repository's first commit), through `git check-ignore --no-index` on a throwaway bare repository.
pub fn ignored_files(root: &Path, files: &[String]) -> Result<Vec<String>> {
    static PROBE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = PROBE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let probe = std::env::temp_dir().join(format!(
        "regia-public-export-probe-{}-{n}.git",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&probe);
    let init = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&probe)
        .output()
        .context("run git init")?;
    if !init.status.success() {
        bail!("git init --bare {} failed", probe.display());
    }
    let mut child = Command::new("git")
        .env("GIT_DIR", &probe)
        .env("GIT_WORK_TREE", root)
        .current_dir(root)
        .args(["check-ignore", "--no-index", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("run git check-ignore")?;
    let mut stdin = child.stdin.take().context("check-ignore stdin")?;
    let list = files.join("\n");
    let writer = std::thread::spawn(move || stdin.write_all(list.as_bytes()));
    let out = child.wait_with_output().context("wait for git check-ignore")?;
    let _ = writer.join();
    let _ = fs::remove_dir_all(&probe);
    // Exit 1 means nothing is ignored; 128 is an error.
    if out.status.code() == Some(128) {
        bail!("git check-ignore failed in {}", root.display());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// Every file under `root`, as sorted `/`-separated relative paths (`.git` skipped).
pub fn walk(root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for entry in
            fs::read_dir(root.join(&rel)).with_context(|| format!("read {}", root.join(&rel).display()))?
        {
            let entry = entry?;
            let name = entry.file_name();
            if rel.as_os_str().is_empty() && name == ".git" {
                continue;
            }
            let child = rel.join(&name);
            if entry.file_type()?.is_dir() {
                stack.push(child);
            } else {
                out.push(child.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn load_manifest(root: &Path, args: &Args) -> Result<Manifest> {
    let text = match (&args.manifest, &args.rev) {
        (Some(p), _) => fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?,
        (None, Some(rev)) => String::from_utf8(git(root, &["show", &format!("{rev}:{MANIFEST_PATH}")])?)
            .context("manifest is not UTF-8")?,
        (None, None) => fs::read_to_string(root.join(MANIFEST_PATH)).with_context(|| {
            format!("read {MANIFEST_PATH} (the public export does not ship it; pass --manifest)")
        })?,
    };
    parse_manifest(&text)
}

/// Run `cargo xtask public-export`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let root = args.repo.as_deref().unwrap_or(root);
    if let Some(term) = &args.hash_term {
        for h in hashed_entries("(label)", term) {
            println!(
                "[[hashed]]\nlabel = \"{}\"\nwords = {}\nfirst = \"{}\"\nblake3 = \"{}\"\n",
                h.label, h.words, h.first, h.blake3
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    if args.out.is_none() && args.check.is_none() {
        bail!("pass --rev REV --out DIR to export, and/or --check DIR to scan an export");
    }
    // The verdict of this command is used to publish, so a missing term list is a failure.
    crate::partner_names::require_list()?;
    // The snapshot commit's own text is published with it.
    for text in [&args.message, &args.branch, &args.author].into_iter().flatten() {
        if !crate::partner_names::public_name_hits(text).is_empty() {
            bail!("snapshot_metadata_name: snapshot message, branch and author must use generic names");
        }
    }
    // The author is checked before anything is written, so a bad `--author` leaves no export.
    let author = if args.commit {
        if args.out.is_none() {
            bail!("--commit needs --out");
        }
        Some(crate::public_snapshot::parse_author(
            args.author.as_deref().context("--commit needs --author")?,
        )?)
    } else {
        None
    };
    let mut manifest = load_manifest(root, args)?;
    if args.handout {
        if !args.commit {
            bail!("--handout needs --commit");
        }
        manifest = crate::alpha_handout::handout_manifest(manifest);
    }
    if let Some(out) = &args.out {
        let rev = args.rev.as_deref().context("--out needs --rev")?;
        let commit = String::from_utf8(git(root, &["rev-parse", &format!("{rev}^{{commit}}")])?)?;
        let s = export(root, commit.trim(), out, &manifest)?;
        println!(
            "public-export: {} at {}: {} files, {} bytes; {} tracked files excluded, {} scrubbed",
            out.display(),
            commit.trim(),
            s.files,
            s.bytes,
            s.excluded,
            s.scrubbed
        );
        if s.renamed > 0 {
            println!("  {} file(s) exported under a renamed path", s.renamed);
        }
        if s.overlay_from_worktree {
            println!("  the revision has no overlay directory: the overlay came from the working tree");
        }
        for j in &s.hosted_jobs {
            println!("  job {j} runs on a GitHub-hosted runner");
        }
        for j in &s.dropped_jobs {
            println!("  dropped job {j} (self-hosted or listed in drop_jobs)");
        }
        if s.formatted > 0 {
            println!(
                "  rustfmt re-formatted {} code-scrubbed Rust file(s)",
                s.formatted
            );
        }
        if let Some((name, email)) = author {
            // Fail closed: one hit from the built-in credential rules or the manifest's rules
            // and no repository is made.
            let mut hits = crate::public_snapshot::credential_hits(out)?;
            hits.extend(Checker::new(&manifest)?.check_dir(out)?);
            if args.handout {
                hits.extend(crate::alpha_handout::handout_hits(out)?);
            }
            hits.sort();
            if !hits.is_empty() {
                for h in &hits {
                    println!("{h}");
                }
                println!(
                    "public-export --commit: {} hits in {}: no commit made",
                    hits.len(),
                    out.display()
                );
                return Ok(ExitCode::FAILURE);
            }
            let snapshot = crate::public_snapshot::SnapshotCommit {
                name,
                email,
                time: crate::public_snapshot::source_time(root, commit.trim())?,
                message: args
                    .message
                    .clone()
                    .unwrap_or_else(|| crate::public_snapshot::DEFAULT_MESSAGE.to_string()),
                branch: args
                    .branch
                    .clone()
                    .unwrap_or_else(|| crate::public_snapshot::DEFAULT_BRANCH.to_string()),
            };
            let c = crate::public_snapshot::commit_snapshot(out, &snapshot)?;
            println!(
                "public-export --commit: {} is a local repository with one commit {} on {} (no parent, no remote): {} files, tree {}",
                out.display(),
                c.commit,
                snapshot.branch,
                c.files,
                c.tree
            );
            if args.handout {
                println!(
                    "  alpha handout: {} at the root links {}",
                    crate::alpha_handout::HANDOUT_PAGE,
                    crate::alpha_handout::INTAKE_PAGES.join(" and ")
                );
            }
        }
    }
    if let Some(dir) = &args.check {
        let mut hits = Checker::new(&manifest)?.check_dir(dir)?;
        hits.extend(crate::public_snapshot::credential_hits(dir)?);
        hits.extend(
            crate::partner_names::public_scan_dir(dir)?
                .into_iter()
                .map(|h| Hit {
                    path: h.path,
                    line: h.line,
                    rule: "game-name".to_string(),
                    detail: h.term,
                }),
        );
        hits.sort();
        let mut per_rule: BTreeMap<&str, usize> = BTreeMap::new();
        for h in &hits {
            println!("{h}");
            *per_rule.entry(h.rule.as_str()).or_default() += 1;
        }
        let rules: Vec<String> = per_rule.iter().map(|(r, n)| format!("{r} {n}")).collect();
        println!(
            "public-export --check {}: {} hits{}",
            dir.display(),
            hits.len(),
            if rules.is_empty() {
                String::new()
            } else {
                format!(" ({})", rules.join(", "))
            }
        );
        if !hits.is_empty() {
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic pipeline fixtures do not require private publication data.
    fn export(repo: &Path, rev: &str, out: &Path, manifest: &Manifest) -> Result<ExportSummary> {
        super::export_checked(repo, rev, out, manifest)
    }

    #[test]
    fn globs_match_like_gitignore_paths() {
        let g = Glob::new("docs/evidence/").expect("test fixture");
        assert!(g.matches("docs/evidence/a/b.log"));
        assert!(!g.matches("docs/evidence.md"));
        let g = Glob::new("**/LANE-REPORT.md").expect("test fixture");
        assert!(g.matches("LANE-REPORT.md"));
        assert!(g.matches("crates/x/LANE-REPORT.md"));
        let g = Glob::new("docs/releases/v*-*.md").expect("test fixture");
        assert!(g.matches("docs/releases/v0.1.28-public-export.md"));
        assert!(!g.matches("docs/releases/v0.6.1.md"));
        assert!(!g.matches("docs/releases/sub/v0.1-a.md"));
        let g = Glob::new("*.tsv").expect("test fixture");
        assert!(g.matches("branch-triage.tsv"));
        assert!(!g.matches("docs/x.tsv"));
    }

    #[test]
    fn scrub_rewrites_text_and_only_comments_in_code() {
        let m = parse_manifest(
            r#"
[[scrub]]
pattern = '(?i)\bhostzed\b'
replace = "the build host"

[[scrub]]
pattern = '203\.0\.113\.9'
replace = "192.0.2.9"
code = true
"#,
        )
        .expect("test fixture");
        let s = Scrubber::new(&m).expect("test fixture");
        assert_eq!(
            s.apply("a.md", "ran on Hostzed\n").as_deref(),
            Some("ran on the build host\n")
        );
        let code = "// ran on hostzed\nlet h = \"hostzed\";\n";
        assert_eq!(
            s.apply("a.rs", code).as_deref(),
            Some("// ran on the build host\nlet h = \"hostzed\";\n")
        );
        assert_eq!(s.apply("a.md", "nothing\n"), None);
        let both = "// at 203.0.113.9 on hostzed\nlet ip = \"203.0.113.9\"; // hostzed\n";
        assert_eq!(
            s.apply("x/b.rs", both).as_deref(),
            Some("// at 192.0.2.9 on the build host\nlet ip = \"192.0.2.9\"; // hostzed\n")
        );
    }

    /// A binary rule rewrites bytes in place, only in the files it names, and never changes a
    /// file's length.
    #[test]
    fn binary_rules_rewrite_bytes_without_changing_length() {
        let m = parse_manifest(
            r#"
[[scrub]]
paths = ["**/*.bin"]
pattern = 'HOST'
replace = "GAME"
binary = true
"#,
        )
        .expect("test fixture");
        let s = Scrubber::new(&m).expect("test fixture");
        let data = b"HOST\x00\xff HOST".as_slice();
        assert_eq!(
            s.apply_binary("a/b.bin", data).expect("same length"),
            Some(b"GAME\x00\xff GAME".to_vec())
        );
        assert_eq!(s.apply_binary("a/b.dat", data).expect("other file"), None);
        assert_eq!(s.apply("a/b.bin", "HOST\n"), None);

        let longer = parse_manifest(
            "[[scrub]]\npaths = [\"**/*.bin\"]\npattern = 'HOST'\nreplace = \"LONGER\"\nbinary = true\n",
        )
        .expect("test fixture");
        let s = Scrubber::new(&longer).expect("test fixture");
        assert!(s.apply_binary("a/b.bin", data).is_err());
    }

    /// A data file a test reads by name (`docs/perf/budgets.ron` names the bench row
    /// `….the build server` the test asks for) gets the code rewrite its reader gets, not the prose one;
    /// other files keep the prose rewrite, and a `skip` still holds.
    #[test]
    fn data_as_code_files_get_only_the_code_rewrites() {
        let m = parse_manifest(
            r#"
data_as_code = ["docs/perf/*.ron", "tools/keep.txt"]

[[scrub]]
pattern = '(?i)\bhostzed\b'
replace = "the build host"

[[scrub]]
code = true
paths = ["crates/**"]
pattern = '(?i)\bhostzed\b'
replace = "buildhost"

[[scrub]]
code = true
skip = ["tools/keep.txt"]
pattern = '/srv/zed-'
replace = "/srv/build-"
"#,
        )
        .expect("test fixture");
        let s = Scrubber::new(&m).expect("test fixture");
        let row = "name: \"bench.hostzed\",\nnote: \"on hostzed, /srv/zed-data\",\n";
        assert_eq!(
            s.apply_code("docs/perf/budgets.ron", row),
            Some((
                "name: \"bench.buildhost\",\nnote: \"on buildhost, /srv/build-data\",\n".to_string(),
                false
            ))
        );
        let code = "let n = \"bench.hostzed\";\n";
        assert_eq!(
            s.apply("crates/x/src/lib.rs", code).as_deref(),
            Some("let n = \"bench.buildhost\";\n")
        );
        assert_eq!(
            s.apply("docs/guide.md", "ran on hostzed\n").as_deref(),
            Some("ran on the build host\n")
        );
        assert_eq!(
            s.apply("tools/keep.txt", "keep /srv/zed-x on hostzed\n")
                .as_deref(),
            Some("keep /srv/zed-x on buildhost\n")
        );
    }

    #[test]
    fn host_name_in_identifier_catches_code_left_by_comment_scrubs() {
        check_host_identifier_fixture(Path::new(env!("CARGO_MANIFEST_DIR")));
    }

    #[test]
    fn host_identifier_regression_runs_without_private_export_manifest() {
        // Public exports omit the private manifest. Exercise the same regression body with
        // that filesystem layout, without renaming files in the source tree or changing env vars.
        let root = regia_test_utils::unique_temp_dir("exported-identifier-regression");
        fs::create_dir_all(&root).expect("empty public fixture root");
        let result = std::panic::catch_unwind(|| check_host_identifier_fixture(&root));
        fs::remove_dir_all(&root).expect("remove public fixture root");
        assert!(
            result.is_ok(),
            "the exported identifier regression must run without the excluded private manifest"
        );
    }

    fn check_host_identifier_fixture(root: &Path) {
        // A synthetic policy keeps the exported tests independent of the private manifest.
        // The private-only integration test also exercises the reviewed production policy.
        let manifest = parse_manifest(
            r#"
[[scrub]]
pattern = '(?i)\bhostzed\b'
replace = "the build host"

[[scrub]]
pattern = 'REGIA_HOSTZED'
replace = "REGIA_BUILDHOST_OLD"

[[scrub]]
pattern = '\bwindows-oldhost\b'
replace = "windows-build-host"

[[rule]]
id = "host_name_in_identifier"
pattern = '(?i)\w*hostzed\w*|\bwindows-oldhost\b'
"#,
        )
        .expect("self-contained manifest");
        let scrubber = Scrubber::new(&manifest).expect("fixture scrubs");
        let checker = Checker::new(&manifest).expect("fixture checks");
        let host = "HOSTZED";
        let old_folder = "windows-oldhost";
        for relative in ["xtask/fixture.rs", "crates/example/fixture.wgsl"] {
            let path = root.join(relative);
            let path = path.to_str().expect("fixture path");
            let comment = format!("// REGIA_{host} {old_folder}\n");
            let scrubbed = scrubber.apply(path, &comment).expect("comments are scrubbed");
            let mut comment_hits = Vec::new();
            checker.check_text(path, &scrubbed, &mut comment_hits);
            assert!(comment_hits.is_empty(), "{comment_hits:?}");
            for code in [
                format!("let REGIA_{host} = 1;\n"),
                format!("let host = \"REGIA_{host}\";\n"),
                format!("let evidence = \"{old_folder}\";\n"),
            ] {
                let scrubbed = scrubber.apply(path, &code);
                assert_eq!(scrubbed, None, "code must remain unchanged");
                let mut hits = Vec::new();
                checker.check_text(path, &code, &mut hits);
                assert!(
                    hits.iter().any(|hit| hit.rule == "host_name_in_identifier"
                        && hit.path == path
                        && hit.line == 1),
                    "{hits:?}"
                );
            }
        }
        let mut hits = Vec::new();
        checker.check_text("fixture.rs", "let host = \"REGIA_BUILDHOST\";\n", &mut hits);
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn self_hosted_jobs_are_dropped_and_empty_files_go() {
        let wf = "on:\n  push:\njobs:\n  linux:\n    runs-on: ubuntu-24.04\n    steps: []\n  windows:\n    # vm\n    runs-on: [self-hosted, Windows]\n    steps: []\n  docs:\n    runs-on: ubuntu-24.04\n";
        let (kept, dropped) = drop_self_hosted(wf);
        assert_eq!(dropped, vec!["windows".to_string()]);
        let kept = kept.expect("test fixture");
        assert!(kept.contains("  linux:") && kept.contains("  docs:"));
        assert!(!kept.contains("self-hosted"));
        let only = "jobs:\n  gpu:\n    runs-on: [self-hosted, Linux]\n";
        assert_eq!(drop_self_hosted(only).0, None);
    }

    #[test]
    fn self_hosted_jobs_are_dropped_when_runs_on_uses_a_yaml_list() {
        let wf = "jobs:\n  gpu:\n    runs-on:\n      - self-hosted\n      - Linux\n    steps: []\n";
        let (kept, dropped) = drop_self_hosted(wf);
        assert_eq!(dropped, vec!["gpu".to_string()]);
        assert_eq!(kept, None);
    }

    #[test]
    fn self_hosted_runs_on_mapping_expression_and_comments() {
        let wf = "jobs:\n  grouped:\n    runs-on:\n      group: farm\n      labels: [self-hosted, gpu]\n    steps: []\n  \
                  matrixed:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, self-hosted]\n    runs-on: ${{ matrix.os }}\n  \
                  listed:\n    runs-on:\n      # a self-hosted pool was tried here\n      - ubuntu-24.04\n    env:\n      NOTE: self-hosted\n  \
                  commented:\n    runs-on: ubuntu-24.04 # not self-hosted\n  \
                  public_matrix:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, windows-2025]\n    runs-on: ${{ matrix.os }}\n";
        let (kept, dropped) = drop_self_hosted(wf);
        assert_eq!(dropped, vec!["grouped".to_string(), "matrixed".to_string()]);
        let kept = kept.expect("three jobs stay");
        for job in ["  listed:", "  commented:", "  public_matrix:"] {
            assert!(kept.contains(job), "{job} kept: {kept}");
        }
        assert!(!kept.contains("group: farm") && !kept.contains("os: [ubuntu-24.04, self-hosted]"));
    }

    #[test]
    fn in_code_tells_comments_strings_and_chars_from_code() {
        let at = |src: &str| in_code(src, src.find("HERE").expect("marker"));
        assert!(at("fn f() { HERE }"));
        assert!(!at("// HERE"));
        assert!(!at("let a = 1; // HERE"));
        assert!(!at("/* HERE */"));
        assert!(!at("/* outer /* inner */ HERE */"));
        assert!(at("/* outer /* inner */ */ HERE"));
        assert!(at("/* one */\nHERE"));
        assert!(!at("let s = \"multi\nline HERE\";"));
        assert!(at("let s = \"a \\\" b\"; HERE"));
        assert!(!at("let s = r#\"a \" HERE\"#;"));
        assert!(at("let s = r#\"a \" b\"#; HERE"));
        assert!(at("let s = br\"x\"; HERE"));
        assert!(at("let q = '\"'; HERE"));
        assert!(at("let q = '\\''; HERE"));
        assert!(at("fn f<'a>(x: &'a str) -> &'a str { HERE }"));
        assert!(at("let c = 'é'; /* x */ HERE"));
        assert!(at("let r#type = 1; HERE"));
        assert!(at("let s = \"// not a comment\"; HERE"));
        assert!(at("let s = \"/* not a comment\"; HERE"));
    }

    #[cfg(unix)]
    #[test]
    fn check_dir_checks_symlink_targets() {
        let dir = regia_test_utils::unique_temp_dir("public-export-link-target");
        fs::create_dir_all(&dir).expect("test fixture");
        std::os::unix::fs::symlink("/srv/hostzed/cache", dir.join("cache")).expect("test fixture");
        std::os::unix::fs::symlink("README.md", dir.join("readme-link")).expect("test fixture");
        let m = parse_manifest("[[rule]]\nid = \"host\"\npattern = 'hostzed'\n").expect("test fixture");
        let hits = Checker::new(&m)
            .expect("test fixture")
            .check_dir(&dir)
            .expect("test fixture");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!((hits[0].path.as_str(), hits[0].rule.as_str()), ("cache", "host"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashed_terms_hit_without_printing_the_term() {
        let m = Manifest {
            hashed: hashed_entries("the test name", "Zed Quux Co"),
            ..Manifest::default()
        };
        let c = Checker::new(&m).expect("test fixture");
        let mut hits = Vec::new();
        c.check_text(
            "a.md",
            "Licensor: zed quux co.\nzedquuxco here\nzed quux only\n",
            &mut hits,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].line, hits[1].line), (1, 2));
        assert!(
            hits.iter()
                .all(|h| h.detail == "the test name" && !h.detail.contains("quux"))
        );
    }

    #[test]
    fn rules_respect_paths_skip_allow_and_redact() {
        let m = parse_manifest(
            r#"
[[rule]]
id = "mail"
pattern = '[a-z]+@[a-z]+\.[a-z]+'
allow = ["contact@example.com"]
allow_pattern = '[a-z]+@[a-z]+\.invalid'
skip = ["vendor/**"]

[[rule]]
id = "token"
pattern = 'tok_[A-Za-z0-9]{8}'
paths = ["**/*.md"]
redact = true
"#,
        )
        .expect("test fixture");
        let c = Checker::new(&m).expect("test fixture");
        let mut hits = Vec::new();
        // Built at run time so this file carries no address the real manifest would flag.
        let me = format!("me@{}.net", "home");
        c.check_text(
            "a.md",
            &format!("write contact@example.com or {me}\ntok_ABCDEFGH t@x.invalid\n"),
            &mut hits,
        );
        c.check_text("vendor/x.md", &format!("{me}\n"), &mut hits);
        c.check_text("a.rs", "tok_ABCDEFGH\n", &mut hits);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].detail, me);
        assert_eq!(
            (hits[1].rule.as_str(), hits[1].line, hits[1].detail.as_str()),
            ("token", 2, "(redacted)")
        );
    }

    #[test]
    fn check_dir_reports_missing_licence_marker_includes_links_and_size() {
        let dir = regia_test_utils::unique_temp_dir("public-export-check");
        fs::create_dir_all(dir.join("c/src")).expect("test fixture");
        fs::write(dir.join("c/Cargo.toml"), "[package]\n").expect("test fixture");
        fs::write(
            dir.join("c/src/lib.rs"),
            "const A: &str = include_str!(\"../gone.md\");\nconst B: &str = include_str!(\"lib.rs\");\n\
             //! include_str!(\"../doc.md\")\nlet t = \"include_str!(\\\"../fixture.md\\\")\";\n",
        )
        .expect("test fixture");
        fs::write(
            dir.join("AGENTS.md"),
            "# builder\nSee [install](book/start/install.md).\n",
        )
        .expect("test fixture");
        fs::write(dir.join("big.bin"), vec![0u8; 2048]).expect("test fixture");
        fs::write(dir.join(".gitignore"), "/hidden/\n").expect("test fixture");
        fs::create_dir_all(dir.join("hidden")).expect("test fixture");
        fs::write(dir.join("hidden/skill.md"), "x\n").expect("test fixture");
        let m = Manifest {
            required: vec!["LICENSE".to_string()],
            agents_marker: Some("<!-- user manual -->".to_string()),
            link_check: vec!["AGENTS.md".to_string()],
            max_file_bytes: Some(1024),
            ..Manifest::default()
        };
        let hits = Checker::new(&m)
            .expect("test fixture")
            .check_dir(&dir)
            .expect("test fixture");
        let rules: Vec<&str> = hits.iter().map(|h| h.rule.as_str()).collect();
        assert_eq!(
            rules,
            vec![
                "builder_manual",
                "link_missing",
                "required_missing",
                "file_too_large",
                "include_missing",
                "ignored_by_gitignore"
            ],
            "{hits:?}"
        );
        assert_eq!((hits[1].line, hits[4].line), (2, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_dir_skips_include_macros_inside_block_comments() {
        let dir = regia_test_utils::unique_temp_dir("public-export-block-comment");
        fs::create_dir_all(dir.join("c/src")).expect("test fixture");
        fs::write(dir.join("c/Cargo.toml"), "[package]\n").expect("test fixture");
        fs::write(
            dir.join("c/src/lib.rs"),
            "/*\ninclude_str!(\"../gone.md\")\n*/\nconst OK: &str = include_str!(\"lib.rs\");\n",
        )
        .expect("test fixture");
        let hits = Checker::new(&Manifest::default())
            .expect("test fixture")
            .check_dir(&dir)
            .expect("test fixture");
        assert!(!hits.iter().any(|h| h.rule == "include_missing"), "{hits:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_filters_scrubs_and_overlays_a_revision() {
        let repo = regia_test_utils::unique_temp_dir("public-export-repo");
        let put = |rel: &str, text: &str| {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        };
        put("AGENTS.md", "builder manual\n");
        put("secret/notes.txt", "internal\n");
        put("docs/a.md", "ran on hostzed\n");
        put("ov1/AGENTS.md", "user one\n");
        put("ov1/README.md", "readme one\n");
        put("ov2/AGENTS.md", "user two on hostzed\n");
        put("sk/setup/SKILL.md", "skill\n");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("test fixture");
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "fixture"]);
        let m = parse_manifest(
            r#"
exclude = ["secret/", "AGENTS.md"]

[[overlay]]
from = "ov1"

[[overlay]]
from = "ov2"

[[overlay]]
from = "sk"
to = ".claude/skills"

[[scrub]]
pattern = 'hostzed'
replace = "the build host"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-out");
        let _ = fs::remove_dir_all(&out);
        let s = export(&repo, "HEAD", &out, &m).expect("test fixture");
        let files = walk(&out).expect("test fixture");
        assert_eq!(
            files,
            vec![
                ".claude/skills/setup/SKILL.md",
                "AGENTS.md",
                "README.md",
                "docs/a.md"
            ],
            "{files:?}"
        );
        assert_eq!(
            fs::read_to_string(out.join("AGENTS.md")).expect("test fixture"),
            "user two on the build host\n"
        );
        assert_eq!(
            fs::read_to_string(out.join("docs/a.md")).expect("test fixture"),
            "ran on the build host\n"
        );
        assert_eq!(
            (s.files, s.excluded, s.scrubbed, s.overlay_from_worktree),
            (4, 2, 2, false)
        );
        assert!(
            export(&repo, "HEAD", &out, &m).is_err(),
            "a non-empty output directory is refused"
        );
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// A scrub that rewrites a heading also rewrites every link to that heading, and the slug is
    /// the slug of the rewritten heading (no spaces). An excluded decision log exports as a
    /// heading-number stub (ADR-15637). The anchor check is the book's, not a second slugger.
    #[test]
    fn scrubbed_headings_keep_book_anchors_and_decisions_export_as_a_stub() {
        let partner = ["B", "Z", "-28"].concat();
        let low = partner.to_ascii_lowercase();
        let terrain_old = format!("{low}-terrain-surface-and-classic-fog-adr-11442");
        let network_old = format!("{low}-network-admission-sequences-adr-11098");
        let terrain_new = "a-partner-game-terrain-surface-and-classic-fog-adr-11442";
        let network_new = "a-partner-game-network-admission-sequences-adr-11098";
        let look_old = "short-owner-look-no-flashing-display-needed";
        let look_new = "short-maintainer-look-no-flashing-display-needed";
        let links = format!(
            "# Index\n\n\
             [terrain](../COVERAGE.md#{terrain_old})\n\
             [net](../agents/fuzzing.md#{network_old})\n\
             [look](../agents/photosensitivity.md#{look_old})\n\
             [ready](../COVERAGE.md#{terrain_new})\n"
        );
        let repo = fixture_repo(
            "public-export-anchors",
            &[
                (
                    "book/COVERAGE.md",
                    &format!("# Coverage\n\n## {partner} terrain surface and classic fog (ADR-11442)\n"),
                ),
                (
                    "book/agents/fuzzing.md",
                    &format!("# Fuzzing\n\n## {partner} network admission sequences (ADR-11098)\n"),
                ),
                (
                    "book/agents/photosensitivity.md",
                    "# Photosensitivity\n\n## Short owner look (no flashing display needed)\n",
                ),
                ("book/manual/index.md", &links),
                ("book/reference/index.md", &links),
                (
                    "docs/decisions.md",
                    "# Architecture decision records\n\n\
                     secret process note\n\n\
                     ## ADR-004: kept out of the export\n\n\
                     The body names a private project.\n\n\
                     ## ADR-010: also kept out\n",
                ),
            ],
        );
        let manifest = format!(
            r#"
exclude = ["docs/decisions.md"]

[[scrub]]
code = true
pattern = '(?i)\b{partner}\b'
replace = "a partner game"

[[scrub]]
pattern = '\bowner (look)\b'
replace = "maintainer $1"
"#
        );
        let m = parse_manifest(&manifest).expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-anchors-out");
        let _ = fs::remove_dir_all(&out);
        export(&repo, "HEAD", &out, &m).expect("test fixture");
        let manual = fs::read_to_string(out.join("book/manual/index.md")).expect("test fixture");
        let reference = fs::read_to_string(out.join("book/reference/index.md")).expect("test fixture");
        let coverage = fs::read_to_string(out.join("book/COVERAGE.md")).expect("test fixture");
        let fuzzing = fs::read_to_string(out.join("book/agents/fuzzing.md")).expect("test fixture");
        let photo = fs::read_to_string(out.join("book/agents/photosensitivity.md")).expect("test fixture");
        assert!(coverage.contains("## a partner game terrain surface and classic fog (ADR-11442)\n"));
        assert!(fuzzing.contains("## a partner game network admission sequences (ADR-11098)\n"));
        assert!(photo.contains("## Short maintainer look (no flashing display needed)\n"));
        for page in [&manual, &reference] {
            assert!(!page.contains(&partner), "{page}");
            assert!(!page.contains(&format!("#{low}-")), "{page}");
            assert!(!page.contains("#a partner game-"), "{page}");
            assert!(!page.contains(look_old), "{page}");
            assert!(page.contains(&format!("../COVERAGE.md#{terrain_new}")), "{page}");
            assert!(
                page.contains(&format!("../agents/fuzzing.md#{network_new}")),
                "{page}"
            );
            assert!(
                page.contains(&format!("../agents/photosensitivity.md#{look_new}")),
                "{page}"
            );
            assert_eq!(
                page.matches(terrain_new).count(),
                2,
                "rewritten link and the already-correct one"
            );
        }
        let anchors = crate::book::markdown_link_errors(&out.join("book")).expect("test fixture");
        assert!(anchors.is_empty(), "{anchors:?}");
        let decisions = fs::read_to_string(out.join("docs/decisions.md")).expect("test fixture");
        assert!(decisions.contains("## ADR-004\n"), "{decisions}");
        assert!(decisions.contains("## ADR-010\n"), "{decisions}");
        assert!(!decisions.contains("secret process note"), "{decisions}");
        assert!(!decisions.contains("private project"), "{decisions}");
        assert!(!decisions.contains("kept out"), "{decisions}");
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// ADR-12053: a whole-word identifier rename (a `code` scrub) and a path rename together keep
    /// the exported crate compiling: the renamed module file, its `mod` line, the renamed
    /// integration test and the constant it names all agree. The private name is built at run
    /// time, so this file carries none of the terms the real manifest checks for.
    #[test]
    fn identifier_and_path_renames_keep_the_exported_crate_compiling() {
        let (up, low) = (["B", "Z", "28"].concat(), ["b", "z", "28"].concat());
        let lib = format!(
            "//! Thin-link floor for {up}.\npub mod {low}_knobs;\n/// The floor.\npub const {up}_MIN_TARGET: u32 = 256;\n"
        );
        let knobs =
            format!("//! Knobs.\n/// The knob.\npub fn {low}() -> u32 {{\n    crate::{up}_MIN_TARGET\n}}\n");
        let test = format!(
            "#[test]\nfn review_{low}_floor() {{\n    assert_eq!(c::{low}_knobs::{low}(), c::{up}_MIN_TARGET);\n}}\n"
        );
        let cargo = "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n";
        let (lib_rs, knobs_rs, test_rs) = (
            "src/lib.rs".to_string(),
            format!("src/{low}_knobs.rs"),
            format!("tests/review_{low}_followups.rs"),
        );
        let repo = fixture_repo(
            "public-export-rename-repo",
            &[
                ("Cargo.toml", cargo),
                (lib_rs.as_str(), lib.as_str()),
                (knobs_rs.as_str(), knobs.as_str()),
                (test_rs.as_str(), test.as_str()),
            ],
        );
        let m = parse_manifest(&format!(
            r#"
[[scrub]]
pattern = '{up}'
replace = "a partner game"

[[scrub]]
code = true
pattern = '{up}'
replace = "PARTNER"

[[scrub]]
code = true
pattern = '{low}'
replace = "partner"

[[rename]]
pattern = '{low}'
replace = "partner"
"#
        ))
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-rename-out");
        let _ = fs::remove_dir_all(&out);
        let s = export(&repo, "HEAD", &out, &m).expect("export");
        let files = walk(&out).expect("test fixture");
        assert_eq!(
            files,
            vec![
                "Cargo.toml",
                "src/lib.rs",
                "src/partner_knobs.rs",
                "tests/review_partner_followups.rs"
            ],
            "{files:?}"
        );
        assert_eq!(s.renamed, 2);
        for f in &files {
            let text = fs::read_to_string(out.join(f)).expect("test fixture");
            assert!(!text.to_lowercase().contains(&low), "{f} still names it:\n{text}");
        }
        assert!(
            fs::read_to_string(out.join("src/lib.rs"))
                .expect("test fixture")
                .starts_with("//! Thin-link floor for a partner game.\n"),
            "the comment gets the prose rewrite"
        );
        let target = regia_test_utils::unique_temp_dir("public-export-rename-target");
        let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let check = Command::new(cargo_bin)
            .current_dir(&out)
            .env("CARGO_TARGET_DIR", &target)
            .args(["check", "--all-targets", "--offline", "--quiet"])
            .output()
            .expect("run cargo check in the export");
        assert!(
            check.status.success(),
            "the renamed export does not compile:\n{}",
            String::from_utf8_lossy(&check.stderr)
        );
        for d in [&repo, &out, &target] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// Two tracked files that one rename maps to the same export path fail the export instead of
    /// one silently replacing the other.
    #[test]
    fn two_files_renamed_onto_one_path_fail_the_export() {
        let repo = fixture_repo(
            "public-export-rename-clash",
            &[("docs/old-a.md", "a\n"), ("docs/new-a.md", "b\n")],
        );
        let m = parse_manifest("[[rename]]\npattern = 'old-'\nreplace = \"new-\"\n").expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-rename-clash-out");
        let _ = fs::remove_dir_all(&out);
        let err = export(&repo, "HEAD", &out, &m).expect_err("a rename clash is refused");
        assert!(
            format!("{err:#}").contains("both export as `docs/new-a.md`"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// ADR-12109: the reviewed manifest's third pass rewrites the process forms of "lane", "owner",
    /// "lead" and "farm" and leaves their technical senses alone: navigation, SIMD and animation
    /// lanes, the lobby and agent-session owner, the lead of a camera rail. It also pins the
    /// replacement-group form (`${2}changes`, not `$2changes`, which names a group "2changes").
    #[test]
    fn process_wording_scrubs_spare_technical_senses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("public-export.toml");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let m = parse_manifest(&text).expect("the reviewed manifest parses");
        let s = Scrubber::new(&m).expect("scrubs compile");
        let out = |path: &str, line: &str| s.apply(path, line).unwrap_or_else(|| line.to_string());
        let rewritten = [
            (
                "book/agents/x.md",
                "The method is lane W-28's (lane R-04, ADR-1).\n",
                "The method is work item W-28's (work item R-04, ADR-1).\n",
            ),
            (
                "book/agents/x.md",
                "This lane adds no method.\n",
                "This change adds no method.\n",
            ),
            (
                "book/agents/x.md",
                "Ported from `lane/sprint-editor-menus`.\n",
                "Ported from work branch `editor-menus`.\n",
            ),
            (
                "book/agents/x.md",
                "It stays off until the owner rules.\n",
                "It stays off until the maintainers rule.\n",
            ),
            (
                "book/agents/x.md",
                "Plates for the owner's look check.\n",
                "Plates for the maintainers' look check.\n",
            ),
            (
                "book/agents/x.md",
                "The lead runs it on a card.\n",
                "The maintainers run it on a card.\n",
            ),
            (
                "book/agents/x.md",
                "## Farm commands and cleanup\n",
                "## Build-machine commands and cleanup\n",
            ),
            (
                "book/agents/x.md",
                "[Motion](ui-theme.md#motion-lane-d8)\n",
                "[Motion](ui-theme.md#motion-work-item-d8)\n",
            ),
            (
                "book/agents/x.md",
                "the v0.7 net lanes merged\n",
                "the v0.7 net changes merged\n",
            ),
            (
                "docs/api-snapshots/BREAKING.md",
                "| x | merged lanes; their lanes' changes |\n",
                "| x | merged changes; their changes |\n",
            ),
        ];
        for (p, line, want) in rewritten {
            assert_eq!(out(p, line), want, "{p}: {line:?}");
        }
        let spared = [
            (
                "docs/provenance.md",
                "| Nav | Agents along a one-way lane; each lane end measures the starts |\n",
            ),
            (
                "docs/releases/v0.5.0.md",
                "`NavLaneGraph::build` compares every lane start; a passage narrower than two lanes\n",
            ),
            (
                "docs/specs/121-world-geometry.md",
                "(each lane the scalar expression's operation)\n",
            ),
            ("crates/regia_nav/src/lanes.rs", "/// Each lane is its own\n"),
            (
                "crates/regia_render/src/pipeline_warm.rs",
                "/// stays inside a 12-lane host and would hide this.\n",
            ),
            (
                "crates/regia_framework/src/camera/rail.rs",
                "// The lead runs off the end: clamped on an open rail.\n",
            ),
            (
                "book/user-guide/networking.md",
                "Members connect to the owner's Steam id; until the owner can launch.\n",
            ),
            (
                "book/agents/x.md",
                "The lobby owner approves; an entity's owner predicts.\n",
            ),
        ];
        for (p, line) in spared {
            assert_eq!(out(p, line), line, "{p} is technical");
        }
    }

    /// ADR-12148: the fourth pass rewrites the work-session senses the third pass left in generic prose
    /// (a work item named by what it built or by its number, its acceptance and report, a contributor's
    /// action) and leaves the vector, net-message, hash, formation and trace lanes alone.
    #[test]
    fn fourth_pass_scrubs_rewrite_work_items_and_spare_technical_lanes() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("public-export.toml");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let m = parse_manifest(&text).expect("the reviewed manifest parses");
        let s = Scrubber::new(&m).expect("scrubs compile");
        let out = |path: &str, line: &str| s.apply(path, line).unwrap_or_else(|| line.to_string());
        let rewritten = [
            (
                "crates/regia_ui/tests/suite/tq_style.rs",
                "//! Test-quality lane (ADR-1744): style value parsing.\n",
                "//! Test-quality pass (ADR-1744): style value parsing.\n",
            ),
            (
                "crates/regia_physics/tests/ccd_oracle.rs",
                "//! Independent checks (added by the verification lane, ADR-2248).\n",
                "//! Independent checks (added by the verification work item, ADR-2248).\n",
            ),
            (
                "crates/regia_render/tests/ddgi.rs",
                "//! the lane's acceptance asks for 1 %.\n",
                "//! the work item's acceptance asks for 1 %.\n",
            ),
            (
                "crates/regia_editor/tests/dsp_audition.rs",
                "/// One of the DSP Graph panel's methods (lane 8177).\n",
                "/// One of the DSP Graph panel's methods (work item 8177).\n",
            ),
            (
                "docs/specs/121-world-geometry.md",
                "lanes 914 / 925 and about 28 lane-hours\n",
                "work items 914 / 925 and about 28 work hours\n",
            ),
            (
                "book/user-guide/merge-gate.md",
                "Formatting: lanes run `cargo fmt --all` before each commit.\n",
                "Formatting: contributors run `cargo fmt --all` before each commit.\n",
            ),
            (
                "docs/specs/78-world-streaming.md",
                "this spec's tests (a lane cannot bless them)\n",
                "this spec's tests (a contributor cannot bless them)\n",
            ),
            (
                "crates/regia_net/src/lobby/hub/join.rs",
                "/// `NotReady` until the behavior lane lands; ADR-8623 lane.\n",
                "/// `NotReady` until the behavior work item lands; ADR-8623 work.\n",
            ),
            (
                "crates/regia_editor/tests/l10n_keys_review.rs",
                "//! Press routing of the pane tools (lane\n",
                "//! Press routing of the pane tools (work item\n",
            ),
            (
                "xtask/src/agent_coverage.rs",
                "// holds other lanes' whole trees.\n",
                "// holds other changes' whole trees.\n",
            ),
            (
                "crates/regia_render/tests/foliage_wind.rs",
                "#[ignore = \"timing print for the lane report; no assertion on time\"]\n",
                "#[ignore = \"timing print for the report; no assertion on time\"]\n",
            ),
        ];
        for (p, line, want) in rewritten {
            assert_eq!(out(p, line), want, "{p}: {line:?}");
        }
        let spared = [
            (
                "book/agents/editor.md",
                "editing one leaves each entity's other lanes as they were.\n",
            ),
            (
                "crates/regia_net/src/server.rs",
                "/// A message on a lane the server does not know, or with no lane byte.\n",
            ),
            (
                "crates/regia_net/src/client.rs",
                "/// stamps, so a server without the clock lane never sees one.\n",
            ),
            (
                "crates/regia_net_soak/tests/migration_journal.rs",
                "/// Four FNV-1a lanes over the canonical encoding.\n",
            ),
            (
                "crates/regia_detsim/src/ai/wingman.rs",
                "/// A V trailing the leader: files step back, wings out at the lane edge.\n",
            ),
            (
                "crates/regia_render/src/render_override.rs",
                "//! instance uses. The override rides the two unused lanes\n",
            ),
            (
                "crates/regia_render/src/ddgi_gpu.rs",
                "// Z lane (ADR-10404). A square map packs the same numbers.\n",
            ),
            (
                "book/agents/gpu-breadcrumbs-and-trace.md",
                "not-recorded range (the lane is already 32 deep).\n",
            ),
            (
                "crates/regia_world_geom/src/checks.rs",
                "// A lane that is neither positive nor zero is negative or NaN.\n",
            ),
            (
                "crates/regia_animation/tests/twist_and_warp_edges.rs",
                "// `Quat::normalize`, whose four-lane dot groups the lanes differently.\n",
            ),
        ];
        for (p, line) in spared {
            assert_eq!(out(p, line), line, "{p} is technical");
        }
    }

    /// A committed git repository holding `files` (path, text), for the export tests.
    fn fixture_repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = regia_test_utils::unique_temp_dir(name);
        for (rel, text) in files {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        }
        let id = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ];
        for args in [
            &["init", "-q"][..],
            &["add", "-A"][..],
            &["commit", "-q", "-m", "fixture"][..],
        ] {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(id)
                .args(args)
                .output()
                .expect("test fixture");
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        }
        repo
    }

    /// `keep_source` exports an overlay's source directory as well as its copy, scrubbed and
    /// excluded like any other file; an overlay without it still leaves its source out.
    #[test]
    fn an_overlay_that_keeps_its_source_exports_both() {
        let repo = fixture_repo(
            "public-export-keep-source",
            &[
                ("ov/AGENTS.md", "user on hostzed\n"),
                ("ov/notes/secret.md", "internal\n"),
                ("sk/setup/SKILL.md", "skill\n"),
            ],
        );
        let m = parse_manifest(
            r#"
exclude = ["ov/notes/"]

[[overlay]]
from = "ov"
keep_source = true

[[overlay]]
from = "sk"
to = ".claude/skills"

[[scrub]]
pattern = 'hostzed'
replace = "the build host"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-keep-source-out");
        let _ = fs::remove_dir_all(&out);
        export(&repo, "HEAD", &out, &m).expect("test fixture");
        let files = walk(&out).expect("test fixture");
        assert_eq!(
            files,
            vec![
                ".claude/skills/setup/SKILL.md",
                "AGENTS.md",
                "notes/secret.md",
                "ov/AGENTS.md"
            ],
            "{files:?}"
        );
        for rel in ["AGENTS.md", "ov/AGENTS.md"] {
            assert_eq!(
                fs::read_to_string(out.join(rel)).expect("test fixture"),
                "user on the build host\n",
                "{rel}"
            );
        }
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// The llms files of a kept overlay source and of the root are written again from the
    /// exported book: a `book/**`-only scrub reaches them, and `llms-txt --check` holds in the export.
    #[test]
    fn the_export_writes_the_llms_files_again_from_the_exported_book() {
        let page = "# Page\n\nA page of the manual.\n";
        let repo = fixture_repo(
            "public-export-llms",
            &[
                (
                    "book/SUMMARY.md",
                    "# Summary\n\n[Introduction](introduction.md)\n",
                ),
                (
                    "book/introduction.md",
                    "# Introduction\n\nThe manual, built on hostzed.\n",
                ),
                ("book/start/assistant-setup.md", page),
                ("book/start/install.md", page),
                ("book/getting-started.md", page),
                (
                    "ov/AGENTS.md",
                    "<!-- m -->\n# Regia Engine\n\nRegia Engine is a game engine.\n\n## Rules\n",
                ),
                ("ov/llms.txt", "stale\n"),
                ("ov/llms-full.txt", "stale, built on hostzed\n"),
            ],
        );
        let m = parse_manifest(
            r#"
regenerate_llms_txt = [".", "ov"]

[[overlay]]
from = "ov"
keep_source = true

[[scrub]]
paths = ["book/**"]
pattern = 'hostzed'
replace = "the build host"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-llms-out");
        let _ = fs::remove_dir_all(&out);
        export(&repo, "HEAD", &out, &m).expect("test fixture");
        for dir in [out.clone(), out.join("ov")] {
            let problems = crate::llms_txt::check_or_write(&out, &dir, true).expect("test fixture");
            assert!(problems.is_empty(), "{}: {problems:?}", dir.display());
            let full = fs::read_to_string(dir.join("llms-full.txt")).expect("test fixture");
            assert!(
                full.contains("built on the build host") && !full.contains("hostzed"),
                "{full}"
            );
        }
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// An exported summary that links a page twice stops the export (mdBook refuses it in the
    /// public docs job).
    #[test]
    fn the_export_refuses_a_summary_that_links_a_page_twice() {
        let repo = fixture_repo(
            "public-export-summary-dup",
            &[
                (
                    "book/SUMMARY.md",
                    "# Summary\n\n- [Ops](agents/ops.md)\n- [Ops, longer title](agents/ops.md)\n",
                ),
                ("book/agents/ops.md", "# Ops\n"),
            ],
        );
        let m = parse_manifest("").expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-summary-dup-out");
        let _ = fs::remove_dir_all(&out);
        let err = export(&repo, "HEAD", &out, &m).expect_err("a repeated summary page must stop the export");
        assert!(
            format!("{err:#}").contains("agents/ops.md is linked 2 times from SUMMARY.md"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// A scrub that changes a pinned fixture re-pins its `.provenance` sidecar to the exported
    /// bytes; an unscrubbed fixture's sidecar and a sidecar pinning other bytes stay as they were.
    #[test]
    fn a_scrubbed_fixture_gets_its_provenance_digest_updated() {
        let fixture = "{\"note\": \"made on hostzed\"}\n";
        let plain = "{\"note\": \"plain\"}\n";
        let pin = |bytes: &str| {
            format!(
                "Portions copied from X.\nblake3 = {}\n",
                blake3::hash(bytes.as_bytes()).to_hex()
            )
        };
        let stale = "blake3 = 0000\n";
        let (pin_a, pin_b) = (pin(fixture), pin(plain));
        let repo = fixture_repo(
            "public-export-provenance",
            &[
                ("fx/a.json", fixture),
                ("fx/a.json.provenance", pin_a.as_str()),
                ("fx/b.json", plain),
                ("fx/b.json.provenance", pin_b.as_str()),
                ("fx/c.json", fixture),
                ("fx/c.json.provenance", stale),
            ],
        );
        let m = parse_manifest(
            r#"
[[scrub]]
pattern = 'hostzed'
replace = "the build host"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-provenance-out");
        let _ = fs::remove_dir_all(&out);
        export(&repo, "HEAD", &out, &m).expect("test fixture");
        let read = |rel: &str| fs::read_to_string(out.join(rel)).expect("test fixture");
        assert_eq!(read("fx/a.json"), "{\"note\": \"made on the build host\"}\n");
        assert_eq!(read("fx/a.json.provenance"), pin(&read("fx/a.json")));
        assert_eq!(read("fx/b.json.provenance"), pin(plain));
        assert_eq!(read("fx/c.json.provenance"), stale);
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn fallback_overlay_from_worktree_is_scrubbed() {
        let repo = regia_test_utils::unique_temp_dir("public-export-worktree-overlay");
        let put = |rel: &str, text: &str| {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        };
        put("docs/a.md", "tracked\n");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("test fixture");
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "fixture"]);
        put("ov/AGENTS.md", "user on hostzed\n");
        let m = parse_manifest(
            r#"
[[overlay]]
from = "ov"

[[scrub]]
pattern = 'hostzed'
replace = "the build host"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-worktree-overlay-out");
        let _ = fs::remove_dir_all(&out);
        let s = export(&repo, "HEAD", &out, &m).expect("test fixture");
        assert!(s.overlay_from_worktree);
        assert_eq!(
            fs::read_to_string(out.join("AGENTS.md")).expect("test fixture"),
            "user on the build host\n"
        );
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    #[cfg(unix)]
    #[test]
    fn fallback_overlay_from_worktree_keeps_symlinks_and_exec_bits() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let repo = regia_test_utils::unique_temp_dir("public-export-worktree-overlay-mode");
        let put = |rel: &str, text: &str| {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        };
        put("docs/a.md", "tracked\n");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("test fixture");
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "fixture"]);
        put("ov/bin/tool.sh", "#!/bin/sh\nexit 0\n");
        let script = repo.join("ov/bin/tool.sh");
        let mut perms = fs::metadata(&script).expect("test fixture").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).expect("test fixture");
        fs::write(repo.join("ov/target.txt"), "target\n").expect("test fixture");
        symlink("target.txt", repo.join("ov/link.txt")).expect("test fixture");
        let m = parse_manifest(
            r#"
[[overlay]]
from = "ov"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-worktree-overlay-mode-out");
        let _ = fs::remove_dir_all(&out);
        let s = export(&repo, "HEAD", &out, &m).expect("test fixture");
        assert!(s.overlay_from_worktree);
        let script_mode = fs::metadata(out.join("bin/tool.sh"))
            .expect("test fixture")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(script_mode, 0o755);
        assert!(
            fs::symlink_metadata(out.join("link.txt"))
                .expect("test fixture")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(out.join("link.txt")).expect("test fixture"),
            PathBuf::from("target.txt")
        );
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    fn linux_runner() -> Vec<HostedRunner> {
        vec![HostedRunner {
            self_hosted: vec!["self-hosted".into(), "linux".into(), "x64".into()],
            hosted: "ubuntu-24.04".into(),
        }]
    }

    #[test]
    fn hosted_runner_sets_become_hosted_labels_and_the_rest_is_dropped() {
        let wf = "name: ci\non:\n  push:\njobs:\n  \
                  linux:\n    name: linux\n    runs-on: [self-hosted, linux, x64]\n    steps: []\n  \
                  listed:\n    runs-on:\n      - self-hosted\n      - Linux # case does not matter\n      - X64\n    steps: []\n  \
                  vm:\n    runs-on: [self-hosted, Windows, X64, ferrite-vm]\n    steps: []\n  \
                  gpu:\n    runs-on: [self-hosted, linux, x64, ferrite-gpu]\n    steps: []\n  \
                  timings:\n    runs-on: [self-hosted, linux, x64]\n    steps: []\n  \
                  cla:\n    runs-on: ubuntu-24.04\n    steps: []\n";
        let w = public_workflow(wf, &linux_runner(), &["timings"]);
        assert_eq!(w.hosted, vec!["linux".to_string(), "listed".to_string()]);
        assert_eq!(
            w.dropped,
            vec!["vm".to_string(), "gpu".to_string(), "timings".to_string()]
        );
        let text = w.text.expect("three jobs stay");
        assert!(
            text.contains("  linux:\n    name: linux\n    runs-on: ubuntu-24.04\n    steps: []\n"),
            "{text}"
        );
        assert!(
            text.contains("  listed:\n    runs-on: ubuntu-24.04\n    steps: []\n"),
            "{text}"
        );
        assert!(text.contains("  cla:\n    runs-on: ubuntu-24.04\n"), "{text}");
        assert!(
            !text.contains("self-hosted") && !text.contains("timings"),
            "{text}"
        );
        assert_eq!(non_hosted_runners(&text), Vec::new());
        // Without a mapping the old behaviour holds: every self-hosted job goes.
        let bare = public_workflow(wf, &[], &[]);
        assert_eq!(bare.hosted, Vec::<String>::new());
        assert_eq!(bare.dropped.len(), 5);
    }

    #[test]
    fn non_hosted_runs_on_fixture_with_self_hosted_labels_fails() {
        // ADR-11157: every form a self-hosted or custom runner can be named in is a finding.
        let wf = "jobs:\n  \
                  scalar:\n    runs-on: self-hosted\n    steps: []\n  \
                  flow:\n    runs-on: [self-hosted, linux, x64]\n    steps: []\n  \
                  block:\n    runs-on:\n      - ubuntu-24.04\n      - sci-tablet\n    steps: []\n  \
                  grouped:\n    runs-on:\n      group: farm\n    steps: []\n  \
                  labelled:\n    runs-on:\n      labels: [kvm]\n    steps: []\n  \
                  matrixed:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, ferrite-vm]\n    runs-on: ${{ matrix.os }}\n    steps: []\n  \
                  included:\n    strategy:\n      matrix:\n        include:\n          - target: x\n            runner: \"self-hosted\"\n    runs-on: ${{ matrix.runner }}\n    steps: []\n  \
                  chosen:\n    runs-on: ${{ github.event_name == 'push' && 'ubuntu-24.04' || 'self-hosted' }}\n    steps: []\n  \
                  json:\n    runs-on: ${{ fromJSON('[\"self-hosted\", \"linux\"]') }}\n    steps: []\n  \
                  input:\n    runs-on: ${{ inputs.runner }}\n    steps: []\n  \
                  nomatrix:\n    runs-on: ${{ matrix.os }}\n    steps: []\n";
        let found = non_hosted_runners(wf);
        let jobs: BTreeSet<&str> = found
            .iter()
            .filter_map(|(_, d)| d.strip_prefix("job `")?.split('`').next())
            .collect();
        let expected: BTreeSet<&str> = [
            "scalar", "flow", "block", "grouped", "labelled", "matrixed", "included", "chosen", "json",
            "input", "nomatrix",
        ]
        .into_iter()
        .collect();
        assert_eq!(jobs, expected, "{found:?}");
        assert!(
            found
                .iter()
                .any(|(line, d)| *line == 3 && d.contains("`self-hosted`")),
            "{found:?}"
        );
        assert!(found.iter().any(|(_, d)| d.contains("`sci-tablet`")), "{found:?}");
        assert!(found.iter().any(|(_, d)| d.contains("group `farm`")), "{found:?}");
        assert!(found.iter().any(|(_, d)| d.contains("`ferrite-vm`")), "{found:?}");
        assert!(
            !found.iter().any(|(_, d)| d.contains("`ubuntu-24.04`")),
            "{found:?}"
        );
        // The hosted forms pass.
        let ok = "jobs:\n  \
                  a:\n    runs-on: ubuntu-24.04\n    steps: []\n  \
                  b:\n    runs-on: [ubuntu-latest]\n    steps: []\n  \
                  c:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, windows-2025, macos-15, ubuntu-24.04-arm, windows-11-arm]\n    runs-on: ${{ matrix.os }}\n    steps: []\n  \
                  d:\n    runs-on: \"macos-14-xlarge\" # quoted\n    steps: []\n  \
                  reusable:\n    uses: ./.github/workflows/other.yml\n";
        assert_eq!(non_hosted_runners(ok), Vec::new());
        for label in [
            "self-hosted",
            "ubuntu",
            "ubuntu-24.04-gpu",
            "windows-vm",
            "macos",
            "Linux",
            "x64",
        ] {
            assert!(!is_github_hosted_label(label), "{label}");
        }
    }

    #[test]
    fn check_dir_reports_self_hosted_runners_in_exported_workflows() {
        let root = regia_test_utils::unique_temp_dir("public-export-runner-check");
        fs::create_dir_all(root.join(".github/workflows")).expect("test fixture");
        fs::write(
            root.join(".github/workflows/ci.yml"),
            "name: ci\non:\n  push:\njobs:\n  ok:\n    runs-on: ubuntu-24.04\n    steps: []\n  private:\n    runs-on: [self-hosted, linux, x64]\n    steps: []\n",
        )
        .expect("test fixture");
        fs::write(root.join("notes.yml"), "jobs:\n  x:\n    runs-on: self-hosted\n").expect("test fixture");
        let hits = Checker::new(&Manifest::default())
            .expect("test fixture")
            .check_dir(&root)
            .expect("test fixture");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(
            (hits[0].path.as_str(), hits[0].line, hits[0].rule.as_str()),
            (".github/workflows/ci.yml", 9, "self_hosted_runner")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn export_rewrites_runners_and_reformats_code_scrubbed_rust() {
        let repo = regia_test_utils::unique_temp_dir("public-export-hosted-repo");
        let put = |rel: &str, text: &str| {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        };
        put("rustfmt.toml", "edition = \"2024\"\nmax_width = 110\n");
        // rustfmt-formatted before the scrub; the shorter path fits on one line after it (the
        // v0.7.2 public CI's `cargo fmt --check` diff in xtask/src/preflight.rs).
        let before = "mod t {\n    fn f(body: &str) {\n        assert_eq!(\n            mount_point_from_mountinfo(body, Path::new(\"/srv/hostzed-data/builder-lanes/x/target\"))\n                .as_deref(),\n            Some(\"/srv/hostzed-data\")\n        );\n    }\n}\n";
        put("xtask/src/m.rs", before);
        put("xtask/src/comment.rs", "// on /srv/hostzed-data\nfn  g() {}\n");
        put(
            ".github/workflows/ci.yml",
            "name: ci\non:\n  push:\njobs:\n  linux:\n    runs-on: [self-hosted, linux, x64]\n    steps: []\n  vm:\n    runs-on: [self-hosted, Windows]\n    steps: []\n",
        );
        put(
            ".github/workflows/times.yml",
            "name: t\non:\n  push:\njobs:\n  linux:\n    runs-on: [self-hosted, linux, x64]\n    steps: []\n",
        );
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("test fixture");
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "fixture"]);
        let mut m = parse_manifest(
            r#"
drop_self_hosted_jobs = [".github/workflows/*.yml"]
drop_jobs = [".github/workflows/times.yml:linux"]

[[hosted_runner]]
self_hosted = ["self-hosted", "linux", "x64"]
hosted = "ubuntu-24.04"

[[scrub]]
code = true
pattern = '/srv/hostzed-'
replace = "/srv/build-"
"#,
        )
        .expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-export-hosted-out");
        let _ = fs::remove_dir_all(&out);
        let s = export(&repo, "HEAD", &out, &m).expect("export");
        assert_eq!(s.formatted, 1, "only the file whose code changed is re-formatted");
        assert_eq!(
            fs::read_to_string(out.join("xtask/src/m.rs")).expect("test fixture"),
            "mod t {\n    fn f(body: &str) {\n        assert_eq!(\n            mount_point_from_mountinfo(body, Path::new(\"/srv/build-data/builder-lanes/x/target\")).as_deref(),\n            Some(\"/srv/build-data\")\n        );\n    }\n}\n"
        );
        assert_eq!(
            fs::read_to_string(out.join("xtask/src/comment.rs")).expect("test fixture"),
            "// on /srv/build-data\nfn  g() {}\n",
            "a comment-only scrub leaves the code as it was"
        );
        assert_eq!(s.hosted_jobs, vec![".github/workflows/ci.yml:linux".to_string()]);
        assert_eq!(
            s.dropped_jobs,
            vec![
                ".github/workflows/ci.yml:vm".to_string(),
                ".github/workflows/times.yml:linux".to_string()
            ]
        );
        assert!(!out.join(".github/workflows/times.yml").exists());
        let ci = fs::read_to_string(out.join(".github/workflows/ci.yml")).expect("test fixture");
        assert_eq!(non_hosted_runners(&ci), Vec::new(), "{ci}");
        // A drop_jobs entry that names no job is a manifest error, not a silent no-op.
        m.drop_jobs = vec![".github/workflows/times.yml:typo".to_string()];
        let out2 = regia_test_utils::unique_temp_dir("public-export-hosted-out2");
        let _ = fs::remove_dir_all(&out2);
        let err = export(&repo, "HEAD", &out2, &m).expect_err("stale drop_jobs entry");
        assert!(format!("{err:#}").contains("times.yml:typo"), "{err:#}");
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
        let _ = fs::remove_dir_all(&out2);
    }

    #[test]
    fn fmt_hits_reports_unformatted_files_of_a_cargo_export() {
        let root = regia_test_utils::unique_temp_dir("public-export-fmt");
        fs::create_dir_all(root.join("src")).expect("test fixture");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fmt_fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .expect("test fixture");
        fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").expect("test fixture");
        assert_eq!(fmt_hits(&root).expect("cargo fmt runs"), Vec::new());
        fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n\npub fn  bad( ) { }\n").expect("test fixture");
        let hits = fmt_hits(&root).expect("cargo fmt runs");
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(
            (hits[0].path.as_str(), hits[0].rule.as_str()),
            ("src/lib.rs", "rustfmt")
        );
        assert!(hits[0].line >= 1, "{hits:?}");
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn explicit_whole_file_scrubs_preserve_order_and_scope() {
        let manifest = parse_manifest(
            r#"
[[scrub]]
code = true
pattern = 'OLD'
replace = 'temporary'
[[scrub]]
code = true
whole_file = true
paths = ['sample.rs']
pattern = '(?s)#\[cfg\(test\)\]\nmod tests \{.*\}\n'
replace = ''
[[scrub]]
code = true
pattern = 'temporary'
replace = 'ready'
"#,
        )
        .expect("scoped multiline manifest");
        let source = "// OLD\nfn OLD() {}\n#[cfg(test)]\nmod tests {\nfn private() {}\n}\n";
        let scrubber = Scrubber::new(&manifest).expect("scrubber");
        assert_eq!(
            scrubber.apply_code("sample.rs", source),
            Some(("// ready\nfn ready() {}\n".into(), true))
        );
        let other = scrubber.apply("other.rs", source).expect("ordinary rewrites");
        assert!(other.contains("mod tests"));
        for (code, paths) in [(false, "['sample.rs']"), (true, "[]")] {
            let text = format!(
                "[[scrub]]\nwhole_file = true\ncode = {code}\npaths = {paths}\npattern = 'a'\nreplace = ''\n"
            );
            let manifest = parse_manifest(&text).expect("manifest syntax");
            assert!(
                Scrubber::new(&manifest).is_err(),
                "whole-file scope must be explicit"
            );
        }
    }

    #[test]
    fn whole_file_scrubs_keep_their_scope_for_code_data() {
        let manifest = parse_manifest(
            r#"
data_as_code = ['data.ron']
[[scrub]]
whole_file = true
code = true
paths = ['sample.rs']
pattern = '(?s)private\nblock'
replace = ''
"#,
        )
        .expect("scoped multiline manifest");
        let scrubber = Scrubber::new(&manifest).expect("scrubber");
        assert!(scrubber.apply("data.ron", "private\nblock").is_none());
        assert_eq!(scrubber.apply("sample.rs", "private\nblock"), Some(String::new()));
    }
}
