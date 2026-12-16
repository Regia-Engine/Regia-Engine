// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-partner-names [--branch NAME]...`: no partner-game name in the tree
//! (ADR-14223, `docs/04-conventions.md` § 17).
//!
//! Regia never names the games that build on it: not in a crate, module, type, function, string
//! literal, file name, test name, feature flag, config key, agent method, book or docs page,
//! release-notes fragment name or ADR title. Prose uses "a partner game", "partner request R32"
//! and "partner report"; test fixture ids use `partner-game`.
//!
//! This module is the matcher and holds no name. The terms are data, in `xtask/partner-names.toml`,
//! which the public export leaves out (ADR-14227). Publishing and packaging require that policy.
//! [`run`] scans the private tree; [`run_public`] (`cargo xtask check-public-names DIR`) scans a
//! built public export, which `public_export.rs` also does before it lets an export stand.
//!
//! # What counts as a hit
//!
//! Every term is matched case-insensitively and bounded by a separator: a character that is not an
//! ASCII letter or digit, or the start or end of the text. `_` and `-` are separators, so
//! identifiers (`foo_TERM_bar`) and file names (`v08-TERM-hub.md`) are hits, while longer words
//! that only start with the same letters are not.
//!
//! The terms come in two kinds ([`Kind`]):
//!
//! - **Names** ([`Kind::Name`]): titles, project ids and identifier prefixes. Always a hit.
//! - **Short codes** ([`Kind::Short`]): a lowercase vector or index identifier in Rust or WGSL
//!   can use the same letters. Only complete identifiers outside comments and literals pass.
//!   The private check also allows numbered indices; the public check allows only the bare code.
//!   The private check also passes a lowercase code in a comment or string of a code file when it
//!   reads as a vector component there: its second letter is an axis (`x`, `y`, `z`, `w`) and a
//!   sibling component of the same point stands on the line as a whole word (`(ax, az) - (bx, …)`,
//!   a BC6H bit layout `by[4] …[4]`). Anywhere else, or with any capital letter, it is a hit. A
//!   short code inside a base64 run (a `data:` URI in a glTF fixture) is data and passes.
//!
//! The list may allow one direct form in private prose under `docs/` (not `docs/releases/`, whose
//! fragments become the public release notes) or `plans/`, standing alone: followed by a letter,
//! digit, `-` or `_` it is part of an identifier or a path and is a hit. File names and branch
//! names get no allowance ([`check_name`]).
//!
//! # The public export is stricter
//!
//! The public check has no allowance, and adds the list's `public` patterns (each with the term in
//! group 1) and, for binary files, `public_binary`.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;

/// Command-line arguments.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Args {
    /// Check these names (a branch, a lane, a file to be created) instead of the tree. Repeatable.
    /// A hit exits 1. No allowance applies to a name.
    #[arg(long)]
    pub branch: Vec<String>,
}

/// The kind of a term, which decides where it may stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A title, a project id or an identifier prefix: a hit everywhere.
    Name,
    /// A lowercase complete code identifier that can name a vector component or index.
    Short,
}

/// The private term list (`xtask/partner-names.toml`) as written.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ListFile {
    /// The terms, most specific first.
    term: Vec<TermRow>,
    /// Regex a whole found term must match to be allowed in private prose.
    allowed_direct: Option<String>,
    /// Extra patterns of the public check; group 1 is the term.
    public: Vec<String>,
    /// Byte pattern of the public check on binary files.
    public_binary: Option<String>,
    /// Lower-case alphanumeric strings [`marker`] looks for.
    squashed: Vec<String>,
}

/// One term: its kind and its regex body, without separators.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TermRow {
    kind: Kind,
    body: String,
}

/// A separator: not an ASCII letter or digit. `_` and `-` count, so identifiers and file names
/// are covered.
const SEP: &str = r"[^A-Za-z0-9]";

/// The compiled list. Empty when the tree carries no list.
#[derive(Debug, Default)]
struct List {
    terms: Vec<(Kind, Regex)>,
    allowed_direct: Option<Regex>,
    public: Vec<Regex>,
    public_binary: Option<regex::bytes::Regex>,
    squashed: Vec<String>,
}

fn list_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("partner-names.toml")
}

fn compile(text: &str) -> Result<List> {
    let file: ListFile = toml::from_str(text).context("parsing the term list")?;
    let re = |p: &str| Regex::new(p).with_context(|| format!("term pattern `{p}`"));
    let mut terms = Vec::new();
    for t in &file.term {
        let pattern = re(&format!(r"(?i)(?:^|{SEP})({})(?:{SEP}|$)", t.body))?;
        anyhow::ensure!(!pattern.is_match(""), "a term must consume at least one byte");
        terms.push((t.kind, pattern));
    }
    anyhow::ensure!(!terms.is_empty(), "the term list has no `[[term]]`");
    anyhow::ensure!(
        !file.squashed.is_empty(),
        "the term list has no packaging markers"
    );
    anyhow::ensure!(
        file.squashed.iter().all(|marker| !marker.is_empty()
            && marker
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
        "packaging markers must be nonempty lowercase ASCII alphanumeric strings"
    );
    let public = file
        .public
        .iter()
        .map(|p| {
            let pattern = re(p)?;
            anyhow::ensure!(
                pattern.captures_len() >= 2 && !pattern.is_match(""),
                "a public pattern must consume bytes and expose capture group 1"
            );
            Ok(pattern)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(List {
        terms,
        allowed_direct: file.allowed_direct.as_deref().map(re).transpose()?,
        public,
        public_binary: file
            .public_binary
            .as_deref()
            .map(|p| regex::bytes::Regex::new(p).with_context(|| format!("term pattern `{p}`")))
            .transpose()?,
        squashed: file.squashed,
    })
}

/// `Ok(None)` when the tree has no list; an unreadable or broken list is an error, kept as text.
static LOADED: LazyLock<Result<Option<List>, String>> = LazyLock::new(|| {
    let path = list_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => compile(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e:#}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
});

static EMPTY: LazyLock<List> = LazyLock::new(List::default);

fn list() -> &'static List {
    match LOADED.as_ref() {
        Ok(Some(list)) => list,
        _ => &EMPTY,
    }
}

/// Whether this tree carries the term list.
///
/// # Errors
///
/// A list that exists but cannot be read or compiled.
pub fn has_list() -> Result<bool> {
    match LOADED.as_ref() {
        Ok(list) => Ok(list.is_some()),
        Err(e) => anyhow::bail!("{e}"),
    }
}

/// Fail unless the term list is present: a check whose verdict is used to publish must not pass
/// for lack of terms.
///
/// # Errors
///
/// A missing or broken list.
pub fn require_list() -> Result<()> {
    required_list(&LOADED).map(|_| ())
}

fn required_list(loaded: &Result<Option<List>, String>) -> Result<&List> {
    match loaded {
        Ok(Some(list)) => Ok(list),
        Ok(None) => anyhow::bail!("name_policy_missing: no term list at {}", list_path().display()),
        Err(e) => anyhow::bail!("name_policy_invalid: {e}"),
    }
}

/// The strings [`marker`] looks for; empty without the list.
pub fn markers() -> &'static [String] {
    &list().squashed
}

/// The first partner marker in `text`, ignoring case and punctuation. Content packaging refuses on
/// it, so it fails closed on a harmless look-alike.
#[must_use]
pub fn marker(text: &str) -> Option<&'static str> {
    let squashed: String = text
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    markers()
        .iter()
        .map(String::as_str)
        .find(|m| squashed.contains(m))
}

/// A base64 run: 40 or more characters of the base64 alphabet with at least one `+` or `/`.
static BASE64_RUN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/]{40,}={0,2}").ok());

/// The shortest base64-alphabet run the public check treats as encoded data.
const ENCODED_RUN_MIN: usize = 120;

/// One term found in a text: its byte range in the text and its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Byte offset of the term's first character.
    pub start: usize,
    /// Byte offset one past the term's last character.
    pub end: usize,
    /// The matched text.
    pub text: String,
    /// Its kind.
    pub kind: Kind,
}

/// Every term in `text`, with no context rules applied (the public export's deny rule, and the
/// file and branch name check). Overlapping finds of different patterns are all listed.
pub fn find_terms(text: &str) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::new();
    for (kind, re) in &list().terms {
        // The separator guard consumes one byte after the term, which would hide a term that
        // starts on that byte; restarting the search at the term's end keeps adjacent terms.
        let mut at = 0;
        while at <= text.len() {
            let Some(caps) = re.captures_at(text, at) else {
                break;
            };
            let Some(m) = caps.get(1) else { break };
            if !out.iter().any(|f| f.start <= m.start() && m.end() <= f.end) {
                out.push(Found {
                    start: m.start(),
                    end: m.end(),
                    text: m.as_str().to_owned(),
                    kind: *kind,
                });
            }
            at = m.end();
        }
    }
    out.sort_by_key(|f| f.start);
    out
}

/// Whether `path` (workspace-relative, `/`-separated) is a code file, where an all-lowercase short
/// code is a vector component or an index.
fn is_code(path: &str) -> bool {
    path.ends_with(".rs") || path.ends_with(".wgsl")
}

/// Whether `path` is docs or plans prose, where the allowed direct form may stand. Release-notes
/// fragments ship in the public notes, so they get no allowance.
fn is_prose_dir(path: &str) -> bool {
    (path.starts_with("docs/") || path.starts_with("plans/"))
        && !path.starts_with("docs/releases/")
        && !(path.ends_with(".rs") || path.ends_with(".wgsl") || path.ends_with(".sh"))
}

/// Whether the byte range `start..end` of `line` lies inside a base64 run.
fn in_base64(line: &str, start: usize, end: usize) -> bool {
    BASE64_RUN.as_ref().is_some_and(|re| {
        re.find_iter(line)
            .any(|m| m.start() <= start && end <= m.end() && m.as_str().contains(['+', '/']))
    })
}

/// The axis letters a two-letter vector component ends in.
const AXES: &[u8] = b"xyzw";

/// A two-letter component name with an optional numeric index: its point letter and its axis.
fn component(word: &str) -> Option<(u8, u8)> {
    match word.trim_end_matches(|c: char| c.is_ascii_digit()).as_bytes() {
        &[point, axis] if point.is_ascii_lowercase() && AXES.contains(&axis) => Some((point, axis)),
        _ => None,
    }
}

/// Whether the lowercase short code `code` reads as a vector component on `line`: it is a point
/// letter plus an axis letter (an optional numeric index after it), and a whole word on the line
/// names another axis of the same point, as in `(ax, az) - (bx, …)` or `bx[4:0] …[4]`. The
/// English word `by` is not counted as a sibling, so prose like "the … lanes by Monday" stays a
/// hit. A code that is not of that shape, or stands alone, gets no allowance.
fn beside_sibling_component(line: &str, code: &str) -> bool {
    let Some((point, axis)) = component(code) else {
        return false;
    };
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.eq_ignore_ascii_case("by"))
        .filter_map(component)
        .any(|(p, a)| p == point && a != axis)
}

/// The terms on one line of the file at `path` that are hits under the context rules.
pub fn line_hits(path: &str, line: &str) -> Vec<Found> {
    let identifiers = crate::comment_lint::code_identifiers(line, !path.ends_with(".wgsl"));
    line_hits_at(path, line, 0, &identifiers)
}

fn line_hits_at(path: &str, line: &str, offset: usize, identifiers: &[std::ops::Range<usize>]) -> Vec<Found> {
    find_terms(line)
        .into_iter()
        .filter(|f| {
            if f.kind == Kind::Short {
                let lower = !f.text.bytes().any(|b| b.is_ascii_uppercase());
                if lower && is_code(path) && identifiers.contains(&(offset + f.start..offset + f.end)) {
                    return false;
                }
                if lower && is_code(path) && beside_sibling_component(line, &f.text) {
                    return false;
                }
                if in_base64(line, f.start, f.end) {
                    return false;
                }
            }
            if is_prose_dir(path)
                && list()
                    .allowed_direct
                    .as_ref()
                    .is_some_and(|re| re.is_match(&f.text))
            {
                // Standing alone: the guard already excluded letters and digits; `-` and `_`
                // after it make it part of an identifier or a path.
                let next = line[f.end..].chars().next();
                if !matches!(next, Some('-' | '_')) {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// The terms in a name (a file path, a branch, a lane): every term is a hit, with no allowance.
pub fn check_name(name: &str) -> Vec<Found> {
    find_terms(name)
}

/// Every term of either partner game on one line of the public export file at `path`. A
/// bare lowercase code identifier in a `.rs` or `.wgsl` file can be a vector component or index.
/// Strings, comments and suffixed codes receive no such exception. Encoded data is skipped.
pub fn public_line_hits(path: &str, line: &str) -> Vec<Found> {
    let identifiers = crate::comment_lint::code_identifiers(line, !path.ends_with(".wgsl"));
    public_matches(path, line, |start, end| identifiers.contains(&(start..end)), true)
}

/// Every public text hit with its one-based line number. The lexer sees the complete source so
/// multiline comments and raw strings cannot acquire the code-identifier exception.
pub fn public_text_hits(path: &str, text: &str) -> Vec<(usize, Found)> {
    full_text_hits(path, text, true)
}

fn full_text_hits(path: &str, text: &str, public: bool) -> Vec<(usize, Found)> {
    let identifiers = if is_code(path) {
        crate::comment_lint::code_identifiers(text, !path.ends_with(".wgsl"))
    } else {
        Vec::new()
    };
    let mut offset = 0;
    let mut hits = Vec::new();
    for (n, raw_line) in text.split_inclusive('\n').enumerate() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let found = if public {
            public_matches(
                path,
                line,
                |start, end| identifiers.contains(&(offset + start..offset + end)),
                true,
            )
        } else {
            line_hits_at(path, line, offset, &identifiers)
        };
        hits.extend(found.into_iter().map(|found| (n + 1, found)));
        offset += raw_line.len();
    }
    hits
}

fn public_matches(
    path: &str,
    line: &str,
    code_at: impl Fn(usize, usize) -> bool,
    encoded_data: bool,
) -> Vec<Found> {
    let mut out: Vec<Found> = find_terms(line)
        .into_iter()
        .filter(|f| {
            let lower = !f.text.bytes().any(|b| b.is_ascii_uppercase());
            !(f.kind == Kind::Short && f.text.len() == 2 && lower && is_code(path) && code_at(f.start, f.end))
        })
        .collect();
    for re in &list().public {
        let mut at = 0;
        while at <= line.len() {
            let Some(m) = re.captures_at(line, at).and_then(|c| c.get(1)) else {
                break;
            };
            if !out.iter().any(|f| f.start <= m.start() && m.end() <= f.end) {
                out.push(Found {
                    start: m.start(),
                    end: m.end(),
                    text: m.as_str().to_owned(),
                    kind: Kind::Name,
                });
            }
            at = m.end();
        }
    }
    if encoded_data {
        out.retain(|f| !in_base64(line, f.start, f.end) || !looks_encoded(line, f.start));
    }
    out.sort_by_key(|f| f.start);
    out
}

/// Whether the base64-alphabet run around `start` is long enough to be encoded data and not a long
/// slash-separated path, which is also a run of that alphabet.
fn looks_encoded(line: &str, start: usize) -> bool {
    let alphabet = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
    let bytes = line.as_bytes();
    let from = bytes[..start]
        .iter()
        .rposition(|&b| !alphabet(b))
        .map_or(0, |i| i + 1);
    let to = bytes[start..]
        .iter()
        .position(|&b| !alphabet(b))
        .map_or(bytes.len(), |i| start + i);
    to - from >= ENCODED_RUN_MIN
}

/// The terms in a public path: every term is a hit.
pub fn public_name_hits(name: &str) -> Vec<Found> {
    public_matches("", name, |_, _| false, false)
}

/// Scan one public file: its path (line 0), then its lines, or its bytes when it is binary.
pub fn public_scan_file(path: &str, bytes: &[u8]) -> Vec<Hit> {
    let hit = |line: usize, term: String| Hit {
        path: path.to_owned(),
        line,
        term,
    };
    let mut hits: Vec<Hit> = public_name_hits(path)
        .into_iter()
        .map(|f| hit(0, f.text))
        .collect();
    match std::str::from_utf8(bytes) {
        Ok(text) if !bytes.contains(&0) => {
            hits.extend(
                public_text_hits(path, text)
                    .into_iter()
                    .map(|(line, found)| hit(line, found.text)),
            );
        }
        _ => {
            if let Some(m) = list().public_binary.as_ref().and_then(|re| re.find(bytes)) {
                hits.push(hit(0, String::from_utf8_lossy(m.as_bytes()).into_owned()));
            }
        }
    }
    hits
}

/// Scan every file of a built export, ignored files included. The top-level `.git` of a committed
/// snapshot and the top-level `target` of a build made inside the export are not part of it. A
/// symlink is judged by its path and its target text, and is not followed.
pub fn public_scan_dir(root: &Path) -> Result<Vec<Hit>> {
    let mut hits = Vec::new();
    let mut dirs = vec![std::path::PathBuf::new()];
    while let Some(rel) = dirs.pop() {
        let dir = root.join(&rel);
        let entries =
            std::fs::read_dir(&dir).with_context(|| format!("reading directory {}", dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("reading directory {}", dir.display()))?;
            let name = entry.file_name();
            if rel.as_os_str().is_empty() && (name == ".git" || name == "target") {
                continue;
            }
            let child = rel.join(&name);
            let path = child.to_string_lossy().replace('\\', "/");
            let kind = entry.file_type().with_context(|| format!("stat {path}"))?;
            if kind.is_dir() {
                dirs.push(child);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(entry.path()).with_context(|| format!("read link {path}"))?;
                hits.extend(public_scan_file(&path, &[]));
                hits.extend(
                    public_name_hits(&target.to_string_lossy())
                        .into_iter()
                        .map(|found| Hit {
                            path: path.clone(),
                            line: 0,
                            term: found.text,
                        }),
                );
            } else {
                let bytes = std::fs::read(entry.path()).with_context(|| format!("reading {path}"))?;
                hits.extend(public_scan_file(&path, &bytes));
            }
        }
    }
    hits.sort_by(|a, b| (&a.path, a.line, &a.term).cmp(&(&b.path, b.line, &b.term)));
    Ok(hits)
}

/// One hit as `path:line: term`, or `path: term (file name or binary content)`.
pub fn public_hit_line(h: &Hit) -> String {
    if h.line == 0 {
        format!("{}: game name `{}` (file name or binary content)", h.path, h.term)
    } else {
        format!("{}:{}: game name `{}`", h.path, h.line, h.term)
    }
}

/// Command-line arguments of `cargo xtask check-public-names`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct PublicArgs {
    /// The built export directory.
    pub dir: std::path::PathBuf,
}

/// Run `cargo xtask check-public-names DIR`.
pub fn run_public(args: &PublicArgs) -> Result<ExitCode> {
    require_list()?;
    let hits = public_scan_dir(&args.dir)?;
    for h in &hits {
        println!("{}", public_hit_line(h));
    }
    println!("check-public-names {}: {} hit(s)", args.dir.display(), hits.len());
    Ok(if hits.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// One hit in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Workspace-relative path.
    pub path: String,
    /// 1-based line number, or 0 for a hit in the path itself.
    pub line: usize,
    /// The matched term.
    pub term: String,
}

/// Scan one file's text. Hits in the path come first (line 0), then the lines in order.
pub fn scan_text(path: &str, text: &str) -> Vec<Hit> {
    let mut hits: Vec<Hit> = check_name(path)
        .into_iter()
        .map(|f| Hit {
            path: path.to_owned(),
            line: 0,
            term: f.text,
        })
        .collect();
    hits.extend(
        full_text_hits(path, text, false)
            .into_iter()
            .map(|(line, found)| Hit {
                path: path.to_owned(),
                line,
                term: found.text,
            }),
    );
    hits
}

/// The tracked files plus the untracked, not-ignored ones (a file a lane is about to add). In a tree
/// with no `.git` (a source export, a build host's copy) every file is a candidate: the walk of
/// [`crate::notices`] that honors `.gitignore` and skips `target` and the project caches.
fn tree_files(root: &Path) -> Result<Vec<String>> {
    if !root.join(".git").exists() {
        return crate::notices::repository_files(root);
    }
    let out = Command::new("git")
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .current_dir(root)
        .output()
        .context("running git ls-files")?;
    anyhow::ensure!(
        out.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut files: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// Scan the tree under `root`. Binary files (a NUL byte, or not UTF-8) are checked by path only.
pub fn scan_tree(root: &Path) -> Result<Vec<Hit>> {
    let mut hits = Vec::new();
    for path in tree_files(root)? {
        let bytes = match std::fs::read(root.join(&path)) {
            Ok(b) => b,
            // Deleted in the working tree but still in the index.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {path}")),
        };
        match std::str::from_utf8(&bytes) {
            Ok(text) if !bytes.contains(&0) => hits.extend(scan_text(&path, text)),
            _ => hits.extend(check_name(&path).into_iter().map(|f| Hit {
                path: path.clone(),
                line: 0,
                term: f.text,
            })),
        }
    }
    Ok(hits)
}

/// Run the check: the names given with `--branch`, or the whole tree.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if !has_list()? {
        println!("check-partner-names: this tree has no term list, nothing to check");
        return Ok(ExitCode::SUCCESS);
    }
    if !args.branch.is_empty() {
        let mut bad = false;
        for name in &args.branch {
            for f in check_name(name) {
                println!("{name}: partner-game name `{}`", f.text);
                bad = true;
            }
        }
        if bad {
            println!("check-partner-names: use generic words (`partner`, `partner-game`) in the name");
            return Ok(ExitCode::FAILURE);
        }
        println!("check-partner-names: {} name(s) clean", args.branch.len());
        return Ok(ExitCode::SUCCESS);
    }
    let hits = scan_tree(root)?;
    for h in &hits {
        if h.line == 0 {
            println!("{}: partner-game name `{}` in the file name", h.path, h.term);
        } else {
            println!("{}:{}: partner-game name `{}`", h.path, h.line, h.term);
        }
    }
    if hits.is_empty() {
        println!("check-partner-names: clean");
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "check-partner-names: {} hit(s); write \"a partner game\", \"partner request R<n>\", \
             \"partner report\" or the fixture id `partner-game` (docs/04-conventions.md § 17)",
            hits.len()
        );
        Ok(ExitCode::FAILURE)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn publication_requires_a_present_valid_policy() {
        assert!(
            required_list(&Ok(None))
                .unwrap_err()
                .to_string()
                .contains("name_policy_missing")
        );
        assert!(
            required_list(&Err("malformed policy".into()))
                .unwrap_err()
                .to_string()
                .contains("name_policy_invalid")
        );
        assert!(compile("[[term]]\nkind = \"name\"\nbody = \"sample\"\n").is_err());
    }

    #[test]
    fn malformed_policy_cannot_disable_a_matcher() {
        for marker in ["", "UPPER", "with-punctuation"] {
            let text = format!("squashed = [{marker:?}]\n[[term]]\nkind = \"name\"\nbody = \"sample\"\n");
            assert!(compile(&text).is_err());
        }
        assert!(compile("squashed = [\"sample\"]\n[[term]]\nkind = \"name\"\nbody = \"\"\n").is_err());
        assert!(compile("squashed = [\"sample\"]\npublic = [\"without_capture\"]\n[[term]]\nkind = \"name\"\nbody = \"sample\"\n").is_err());
    }

    #[test]
    fn a_term_list_compiles_and_a_broken_one_is_an_error() {
        let list =
            compile("squashed = [\"zzgame\"]\n[[term]]\nkind = \"name\"\nbody = \"zzgame\"\n").unwrap();
        assert_eq!(list.terms.len(), 1);
        assert!(list.terms[0].1.is_match("x_ZZGame_y"));
        assert!(!list.terms[0].1.is_match("zzgames"));
        assert!(compile("").is_err());
        assert!(compile("[[term]]\nkind = \"name\"\nbody = \"(\"\n").is_err());
    }
}
