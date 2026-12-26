// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask comment-lint [--check] [--by-dir] [--rule ID] [--path PREFIX]`: comments say what the
//! code does and the technical reason why, nothing else (ADR-12214, `docs/04-conventions.md` § 16).
//!
//! The scan reads every comment (`//`, `///`, `//!`, `/* */`, `/** */`, nested block comments) of the
//! first-party `.rs` and `.wgsl` files that `spdx` covers, plus WGSL comments (`//` and nested
//! `/* */`) inside embedded WGSL string literals in `.rs` files (ADR-16633). Non-WGSL string,
//! raw-string, byte-string, C-string and character literals are skipped. Each comment line is matched
//! against [`RULES`]: who decided or asked
//! for something, which tool or account wrote it, review and audit history, decision dates,
//! commit SHAs, release-history chatter and private machine names. The code senses of the same
//! words are not hits: `owner` as ECS, network or lock ownership, `lane` as a GPU, SIMD, road or
//! navigation lane, `lead` as a lead distance or time.
//!
//! A comment the rules hit that is a technical fact anyway (a pinned test value that looks like a
//! SHA, a date that is part of a data format) is listed in [`ALLOWLIST`] (`docs/ci/comment-lint.toml`)
//! with its path, rule, a substring of the line and the reason.
//!
//! Without `--check` the command prints every hit and exits 0 (report mode); with `--check` it
//! exits 1 when any hit or stale allowlist row remains (`preflight`, CI and the merge gate run
//! `--check`). `--by-dir` prints hit counts per crate directory.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;

/// Workspace-relative path of the allowlist.
pub const ALLOWLIST: &str = "docs/ci/comment-lint.toml";

/// Workspace-relative path of the private term list: one `<rule> <regex>` per line (`#` starts a
/// comment), adding machine, agent, account and partner names to the `people` and `tool` rules.
/// The names are private, so the list is a data file the public export leaves out; without it
/// those two rules keep only their generic patterns.
pub const PRIVATE_TERMS: &str = "xtask/comment-lint-terms.txt";

/// Extra patterns for a rule, read from [`PRIVATE_TERMS`]: each term matches case-insensitively
/// as a whole word.
#[derive(Debug, Default)]
pub struct Terms {
    terms: Vec<(&'static str, Regex)>,
}

impl Terms {
    /// Parse a term list. Each line is `<rule> <regex>`, where `rule` is `people` or `tool`.
    pub fn parse(text: &str) -> Result<Terms> {
        let mut terms = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (rule, term) = line
                .split_once(char::is_whitespace)
                .with_context(|| format!("{PRIVATE_TERMS}:{}: expected `<rule> <regex>`", n + 1))?;
            let rule = match rule {
                "people" => "people",
                "tool" => "tool",
                other => anyhow::bail!("{PRIVATE_TERMS}:{}: unknown rule `{other}`", n + 1),
            };
            let re = Regex::new(&format!(r"(?i)(?:^|[^./\w-])(?:{})\b", term.trim()))
                .with_context(|| format!("{PRIVATE_TERMS}:{}: bad pattern", n + 1))?;
            terms.push((rule, re));
        }
        Ok(Terms { terms })
    }

    /// The term list under `root`, or no terms when the file is absent.
    pub fn load(root: &Path) -> Result<Terms> {
        let path = root.join(PRIVATE_TERMS);
        match std::fs::read_to_string(&path) {
            Ok(text) => Terms::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Terms::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}

/// Command-line arguments.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Args {
    /// Exit 1 when any hit remains (without it the command reports and exits 0).
    #[arg(long)]
    pub check: bool,
    /// Print hit counts per crate directory instead of every hit.
    #[arg(long)]
    pub by_dir: bool,
    /// Only this rule id (repeatable).
    #[arg(long)]
    pub rule: Vec<String>,
    /// Only files whose workspace-relative path starts with this prefix (repeatable).
    #[arg(long)]
    pub path: Vec<String>,
}

/// One comment line: its 1-based line number and its text without the comment markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentLine {
    /// 1-based line number in the file.
    pub line: usize,
    /// The comment text on that line.
    pub text: String,
}

/// One rule: an id, what it catches, the pattern, an optional pattern over the matched text plus
/// the 24 bytes after it that marks the code sense of the same words, and an optional pattern over
/// the whole line that exempts it (a source citation, for `sha`).
pub struct Rule {
    /// Stable id, printed with every hit and used in the allowlist.
    pub id: &'static str,
    /// What the rule catches.
    pub what: &'static str,
    pattern: &'static str,
    code_sense: Option<&'static str>,
    line_exempt: Option<&'static str>,
}

/// The rules, in report order.
pub const RULES: &[Rule] = &[
    Rule {
        id: "person",
        what: "who decided, asked, approved or will run something (owner, maintainer, lead, reviewer)",
        pattern: r"(?i)\bmaintainers?\b|\b(?:per|ask|asked|tell|told) the (?:owner|lead)\b|\b(?:for|until|unless) the lead\b|\bowner(?:'s)? (?:rule|rules|ruling|rulings|decision|decisions|decided|sign-?off|signed off|look|looks|order|ordered|call|blessed|blesses|preference|prefers|direction|reviewed|picked|chose|wanted|ok|okay|accepted|machine|rig|desktop|phone|account|team|scratch)\b|\bthe owner (?:will|must|should|can|may|needs to|has to) (?:run|decide|bless|pick|review|sign|play|look|choose|try)\b|\bowner-(?:deferred|decided|gated|signed|blessed)\b|\bthe lead(?:'s)? (?:decision|decided|decides|ruling|rule|rules|runs|ran|blesses|blessed|must|will|asked|asks|chose|posted|posts|machine|refs|disk|scratch|merges|merged|integrates|reviews|picks|picked)\b|\blead (?:decision|ruling|call)\b|\breviewers?(?:'s)? (?:asked|wanted|found|flagged|noted|pointed|requested|suggested|objected)\b",
        code_sense: None,
        line_exempt: None,
    },
    Rule {
        id: "tool",
        what: "which AI lane, model, account or tool wrote it",
        pattern: r"(?i)\b(?:written|drafted|generated|fixed|reviewed) by (?:an? )?(?:AI|LLM|model|agent account)\b",
        code_sense: Some(r"(?i)^claude(?:\.md|\s+code\b)"),
        line_exempt: None,
    },
    Rule {
        id: "lane",
        what: "a work lane (a lane name, its report or brief, the lane that did something)",
        pattern: r"(?i)\blanes? (?:v\d|w\d|[a-z]{1,2}-?\d+\b|[a-z0-9]+-[a-z0-9]+(?:-[a-z0-9]+)*)|\blane(?:'s)? (?:report|reports|brief|briefs|name|row|notes?|proof|work|found|measured|recorded|added|fixed|landed|lands|merged)\b|\b(?:fix|integ|integration|sprint|review|audit|correctness|later|earlier|previous|follow-up|parallel|sibling|sweep|scrub|look|perf|morph-target|landing) lanes?\b|\bADR-\d+ lane\b|\(lane [a-z]",
        code_sense: Some(
            r"(?i)^(?:later|earlier|previous|other|next|parallel|sibling) lanes? (?:points?|width|widths|index|center|centre|edges?|segments?|changes?|lines?|count)\b",
        ),
        line_exempt: None,
    },
    Rule {
        id: "review",
        what: "review, audit or sprint history (finding numbers, review ids, sprint names, fail-before runs)",
        pattern: r"(?i)\breview(?:er)? (?:finding|findings|round|note|notes|pass|item|items|fix|fixes)\b|\bfindings? #?\d+\b|\b(?:fix)?rev-[a-z0-9]+(?:-[a-z0-9]+)*\b|\bsprint(?:-[a-z0-9]+)+\b|\bsprint \d{4}-\d\d-\d\d\b|\baudit (?:sprint|fix|finding|round)\b|\b(?:sprint|audit|review) (?:audit|lane)\b|\bfail-before\b|\bcorr-[a-z0-9]+(?:-[a-z0-9]+)*\b|\binteg(?:ration)?[-/]v\d+[a-z]?\b|\breviewed (?:head|commit|base)\b|\b(?:the|lane|job) brief(?:\x27s)? (?:item|row|says|asks|step|wants)\b|\bbrief item\b|\bw\d{1,2} (?:item|review|lane|finding)s?\b|\b(?:caught|found|flagged|reported) (?:by|in) (?:the )?(?:review|audit|gate|reviewer|lane)\b",
        code_sense: Some(r"(?i)^rev-(?:parse|list)\b"),
        line_exempt: None,
    },
    Rule {
        id: "decision",
        what: "who chose (we chose, was decided, per the owner)",
        pattern: r"(?i)\bwe (?:chose|choose|decided|decide|picked|went with|agreed|opted|settled)\b|\b(?:it|this|that) was (?:decided|agreed|ruled) (?:by|in|that|to|on)\b|\b(?:decided|agreed|ruled|approved) (?:by|on|in|at) (?:the )?(?:owner|lead|review|meeting|call)\b|\bowner (?:ruled|signed off)\b|\blead (?:approved|ruled|signed off)\b",
        code_sense: None,
        line_exempt: None,
    },
    Rule {
        id: "date",
        what: "a calendar date (decision dates and times)",
        pattern: r"(?:^|[^/\w-])202[5-9]-[01]\d-[0-3]\d(?:[^T\d:/\w]|$)",
        code_sense: None,
        line_exempt: None,
    },
    Rule {
        id: "sibling_source",
        what: "sibling source attribution or snapshot history",
        pattern: r"(?i)(?:adapted|copied|ported|derived|rewritten|moved|taken) from (?:a )?(?:partner game|sibling project)|(?:partner game|sibling project)'s [A-Za-z -]*code (?:copied|ported|adapted)|(?:partner|sibling) snapshot|(?:partner game|sibling project).*?(?:`(?:ir-|tools/|shell-)|commit [0-9a-f]|source pin)",
        code_sense: None,
        line_exempt: None,
    },
    Rule {
        id: "sha",
        what: "a commit SHA",
        pattern: r"(?i)\b(?:commit|sha|at|since|from|before|after|in|on|merged|rev|head|fixed|base|reverted|introduced)\s+`?[0-9a-f]{7,40}\b`?",
        code_sense: None,
        line_exempt: Some(
            r"(?i)\bupstream\b|\brepository\b|\btag v\d|\bGPL|\bApache\b|\bBSD\b|\bMIT\b|\blicen[cs]e",
        ),
    },
    Rule {
        id: "release",
        what: "release-history chatter (which release or gate a line came from)",
        pattern: r"(?i)\b(?:since|until|before|after|from|for|in|on|at|of|by) (?:the )?v0\.\d+(?:\.\d+)?(?:-?rc\d*)?\b(?:[^.\d]|$)|\bv0\.\d+(?:\.\d+)?(?:-?rc\d*)? (?:gate|tag|tagged|release|released|sprint|roll-?up|integration|freeze|burn-?down|follow-ups?|lanes?|rush)\b|\brc\d+ gate\b",
        code_sense: None,
        line_exempt: None,
    },
    Rule {
        id: "people",
        what: "a partner, game, agent or machine name (process context, not code)",
        pattern: r"(?i)\b(?:asked by|requested by) (?:the )?A partner game\b|\bPartner (?:asked|asks|wanted|wants|requested|requests|reported|needs it|ruling|team)\b",
        code_sense: None,
        line_exempt: None,
    },
];

struct Compiled {
    id: &'static str,
    pattern: Regex,
    code_sense: Option<Regex>,
    line_exempt: Option<Regex>,
}

/// Third-party port notices retain their required attribution. Sibling source history is checked
/// separately and receives no attribution exemption.
static ATTRIBUTION: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:portions )?(?:copied|adapted|ported|derived) from\b").ok());

/// WGSL constructs that distinguish an embedded WGSL shader string literal from ordinary Rust
/// strings (attributes, address-space variables, vector/matrix/texture/atomic generics, WGSL
/// builtins and pipeline override declarations). Matched against the non-comment text of a string
/// literal so prose mentioning a WGSL type inside a comment is not treated as shader code.
static EMBEDDED_WGSL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"@(?:vertex|fragment|compute|workgroup_size|builtin|location|group|binding|interpolate|invariant|align|size)\b|\bvar<\s*(?:uniform|storage|workgroup|private|function|push_constant)\b|\b(?:vec[234]|mat[234]x[234]|array|texture_(?:1d|2d|2d_array|3d|cube|cube_array|depth_2d|depth_2d_array|depth_cube|depth_cube_array|multisampled_2d|storage_2d|external)|atomic)<|\b(?:workgroupBarrier|storageBarrier|textureSample|textureSampleLevel|textureSampleGrad|textureLoad|textureDimensions)\s*\(|\boverride\s+[A-Za-z_]\w*\s*:",
    )
    .ok()
});

/// The compiled rules. The patterns are constants; a rule whose pattern does not compile is left
/// out, and `every_rule_compiles_and_ids_are_unique` fails on it.
static COMPILED: LazyLock<Vec<Compiled>> = LazyLock::new(|| {
    RULES
        .iter()
        .filter_map(|r| {
            Some(Compiled {
                id: r.id,
                pattern: Regex::new(r.pattern).ok()?,
                code_sense: match r.code_sense {
                    Some(c) => Some(Regex::new(c).ok()?),
                    None => None,
                },
                line_exempt: match r.line_exempt {
                    Some(c) => Some(Regex::new(c).ok()?),
                    None => None,
                },
            })
        })
        .collect()
});

/// One rule hit on one comment line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Workspace-relative path.
    pub path: String,
    /// 1-based line.
    pub line: usize,
    /// The rule id.
    pub rule: &'static str,
    /// The matched words.
    pub matched: String,
    /// The whole comment line, trimmed.
    pub text: String,
}

impl std::fmt::Display for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: [{}] `{}`: {}",
            self.path, self.line, self.rule, self.matched, self.text
        )
    }
}

/// The rule ids that hit `text` (one comment line), each with the matched words, under the
/// built-in patterns only.
pub fn match_line(text: &str) -> Vec<(&'static str, String)> {
    match_line_with(text, &Terms::default())
}

/// [`match_line`] with the extra `terms` added to their rules.
pub fn match_line_with(text: &str, terms: &Terms) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if ATTRIBUTION.as_ref().is_some_and(|a| a.is_match(text))
        && !COMPILED
            .iter()
            .find(|r| r.id == "sibling_source")
            .is_some_and(|r| r.pattern.is_match(text))
    {
        return out;
    }
    for rule in COMPILED.iter() {
        if rule.line_exempt.as_ref().is_some_and(|e| e.is_match(text)) {
            continue;
        }
        let extra = terms
            .terms
            .iter()
            .filter(|(id, _)| *id == rule.id)
            .map(|(_, re)| re);
        let found = std::iter::once(&rule.pattern)
            .chain(extra)
            .flat_map(|re| re.find_iter(text));
        for m in found {
            let matched = m.as_str().trim_start_matches(|c: char| !c.is_alphanumeric());
            let matched = matched.trim_end_matches(|c: char| !(c.is_alphanumeric() || c == '`'));
            if let Some(code) = &rule.code_sense {
                let start = m.start() + (m.as_str().len() - m.as_str().trim_start().len());
                let end = (m.end() + 24).min(text.len());
                let end = (end..=text.len())
                    .find(|&i| text.is_char_boundary(i))
                    .unwrap_or(text.len());
                let window = text.get(start..end).unwrap_or("");
                if code.is_match(window.trim_start_matches(|c: char| !c.is_alphanumeric())) {
                    continue;
                }
            }
            if rule.id == "sha" && !is_sha_like(matched) {
                continue;
            }
            out.push((rule.id, matched.to_string()));
            break;
        }
    }
    out
}

/// Whether the last word of a `sha` match is a hex token with both a digit and a letter (a plain
/// number such as `in 1000000` is not a SHA).
fn is_sha_like(matched: &str) -> bool {
    let token = matched
        .rsplit(|c: char| c.is_whitespace())
        .next()
        .unwrap_or("")
        .trim_matches('`');
    token.chars().any(|c| c.is_ascii_digit()) && token.chars().any(|c| c.is_ascii_alphabetic())
}

/// Every comment line of a Rust source file. String, raw-string, byte-string and character
/// literals are skipped, block comments nest, and a block comment spanning lines yields one entry
/// per line.
pub fn rust_comments(src: &str) -> Vec<CommentLine> {
    comments(src, true)
}

/// Every comment line of a WGSL source file (`//` and nested `/* */`; WGSL has no strings).
pub fn wgsl_comments(src: &str) -> Vec<CommentLine> {
    comments(src, false)
}

/// Every WGSL comment line (`//` and nested `/* */`) embedded inside a WGSL string literal of a
/// Rust source file, mapped back to its 1-based line number in the Rust file. Non-WGSL strings,
/// byte strings (`b"..."`, `br"..."`) and C strings (`c"..."`, `cr"..."`) are skipped.
pub fn embedded_wgsl_comments(src: &str) -> Vec<CommentLine> {
    let Some(wgsl_re) = EMBEDDED_WGSL.as_ref() else {
        return Vec::new();
    };
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;
    let mut scan_string = |start: usize, line: &mut usize| -> usize {
        let (next, decoded) = decode_rust_string(src, start, line);
        if let Some((text, line_map)) = decoded
            && (text.contains("//") || text.contains("/*"))
        {
            let (wgsl_lines, code_only) = wgsl_comments_and_code(&text);
            if wgsl_re.is_match(&code_only) {
                for mut cl in wgsl_lines {
                    if let Some(&rust_line) = line_map.get(cl.line.saturating_sub(1)) {
                        cl.line = rust_line;
                        out.push(cl);
                    }
                }
            }
        }
        next
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            i = src[i..].find('\n').map_or(b.len(), |n| i + n);
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            let mut j = i + 2;
            while j < b.len() && depth > 0 {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                } else if b[j] == b'\n' {
                    line += 1;
                    j += 1;
                } else {
                    j += 1;
                }
            }
            i = j;
        } else if c == b'"' || is_prefixed_string(b, i) {
            i = scan_string(i, &mut line);
        } else if c == b'\'' {
            i = skip_char_or_lifetime(b, i);
        } else if c.is_ascii_alphanumeric() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                if is_prefixed_string(b, i) {
                    break;
                }
                i += 1;
            }
            if i < b.len() && is_prefixed_string(b, i) {
                i = scan_string(i, &mut line);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Decodes a Rust string literal starting at `start` (plain `"..."` or raw `r"..."`/`r#"..."#`),
/// returning the byte index past the closing delimiter plus `(decoded_text, logical_to_rust_line)`.
/// Byte and C string literals are skipped (`None`).
fn decode_rust_string(src: &str, start: usize, line: &mut usize) -> (usize, Option<(String, Vec<usize>)>) {
    let b = src.as_bytes();
    if matches!(b.get(start), Some(b'b' | b'c')) {
        return (skip_string(b, start, line), None);
    }
    let mut i = start;
    if b.get(i) == Some(&b'r') {
        i += 1;
        let mut hashes = 0usize;
        while b.get(i) == Some(&b'#') {
            hashes += 1;
            i += 1;
        }
        if b.get(i) != Some(&b'"') {
            return (i, None);
        }
        i += 1;
        let content_start = i;
        let mut line_map = vec![*line];
        while i < b.len() {
            match b[i] {
                b'\n' => {
                    *line += 1;
                    line_map.push(*line);
                    i += 1;
                }
                b'"' => {
                    let closes = (0..hashes).all(|k| b.get(i + 1 + k) == Some(&b'#'));
                    if closes {
                        return (
                            i + 1 + hashes,
                            Some((src[content_start..i].to_string(), line_map)),
                        );
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        return (i, Some((src[content_start..i].to_string(), line_map)));
    }
    if b.get(i) != Some(&b'"') {
        return (i, None);
    }
    i += 1;
    let mut decoded = String::new();
    let mut line_map = vec![*line];
    while i < b.len() {
        match b[i] {
            b'\n' => {
                *line += 1;
                decoded.push('\n');
                line_map.push(*line);
                i += 1;
            }
            b'\\' => match b.get(i + 1) {
                Some(b'\n') => {
                    *line += 1;
                    start_line_here(&decoded, &mut line_map, *line);
                    i += 2;
                    while matches!(b.get(i), Some(b' ' | b'\t')) {
                        i += 1;
                    }
                }
                Some(b'\r') if b.get(i + 2) == Some(&b'\n') => {
                    *line += 1;
                    start_line_here(&decoded, &mut line_map, *line);
                    i += 3;
                    while matches!(b.get(i), Some(b' ' | b'\t')) {
                        i += 1;
                    }
                }
                Some(b'n') => {
                    decoded.push('\n');
                    line_map.push(*line);
                    i += 2;
                }
                Some(b'r') => {
                    decoded.push('\r');
                    i += 2;
                }
                Some(b't') => {
                    decoded.push('\t');
                    i += 2;
                }
                Some(b'\\') => {
                    decoded.push('\\');
                    i += 2;
                }
                Some(b'"') => {
                    decoded.push('"');
                    i += 2;
                }
                Some(b'\'') => {
                    decoded.push('\'');
                    i += 2;
                }
                Some(b'0') => {
                    decoded.push('\0');
                    i += 2;
                }
                Some(_) => {
                    i += 1 + src[i + 1..].chars().next().map_or(0, char::len_utf8);
                }
                None => {
                    i += 1;
                }
            },
            b'"' => {
                return (i + 1, Some((decoded, line_map)));
            }
            _ => {
                if let Some(ch) = src[i..].chars().next() {
                    decoded.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }
    (i, Some((decoded, line_map)))
}

/// Moves the decoded line that has no text yet to Rust line `line`, after a string line continuation:
/// in `"a\n\` the text of the second decoded line starts on the next Rust line.
fn start_line_here(decoded: &str, line_map: &mut [usize], line: usize) {
    if (decoded.is_empty() || decoded.ends_with('\n'))
        && let Some(last) = line_map.last_mut()
    {
        *last = line;
    }
}

/// Splits WGSL source into its comment lines and the remaining non-comment code text.
fn wgsl_comments_and_code(src: &str) -> (Vec<CommentLine>, String) {
    let b = src.as_bytes();
    let mut out: Vec<CommentLine> = Vec::new();
    let mut code = String::with_capacity(src.len());
    let mut line = 1usize;
    let mut i = 0usize;
    let push = |out: &mut Vec<CommentLine>, line: usize, text: &str| {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last.line == line
        {
            last.text.push(' ');
            last.text.push_str(t);
            return;
        }
        out.push(CommentLine {
            line,
            text: t.to_string(),
        });
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            code.push('\n');
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = src[i..].find('\n').map_or(b.len(), |n| i + n);
            let body = src[i + 2..end].trim_start_matches(['/', '!']);
            push(&mut out, line, body);
            i = end;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            let mut j = i + 2;
            let mut seg_start = j;
            while j < b.len() && depth > 0 {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    if depth == 0 {
                        push(&mut out, line, block_text(&src[seg_start..j]));
                    }
                    j += 2;
                } else if b[j] == b'\n' {
                    push(&mut out, line, block_text(&src[seg_start..j]));
                    line += 1;
                    j += 1;
                    seg_start = j;
                } else {
                    j += 1;
                }
            }
            code.push(' ');
            i = j;
        } else {
            let run_start = i;
            i += 1;
            while i < b.len() && b[i] != b'\n' && !(b[i] == b'/' && matches!(b.get(i + 1), Some(b'/' | b'*')))
            {
                i += 1;
            }
            code.push_str(&src[run_start..i]);
        }
    }
    (out, code)
}

fn comments(src: &str, rust: bool) -> Vec<CommentLine> {
    let b = src.as_bytes();
    let mut out: Vec<CommentLine> = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;
    let push = |out: &mut Vec<CommentLine>, line: usize, text: &str| {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last.line == line
        {
            last.text.push(' ');
            last.text.push_str(t);
            return;
        }
        out.push(CommentLine {
            line,
            text: t.to_string(),
        });
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = src[i..].find('\n').map_or(b.len(), |n| i + n);
            let body = src[i + 2..end].trim_start_matches(['/', '!']);
            push(&mut out, line, body);
            i = end;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            let mut j = i + 2;
            let mut seg_start = j;
            while j < b.len() && depth > 0 {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    if depth == 0 {
                        push(&mut out, line, block_text(&src[seg_start..j]));
                    }
                    j += 2;
                } else if b[j] == b'\n' {
                    push(&mut out, line, block_text(&src[seg_start..j]));
                    line += 1;
                    j += 1;
                    seg_start = j;
                } else {
                    j += 1;
                }
            }
            i = j;
        } else if rust && (c == b'"' || is_prefixed_string(b, i)) {
            i = skip_string(b, i, &mut line);
        } else if rust && c == b'\'' {
            i = skip_char_or_lifetime(b, i);
        } else if rust && (c.is_ascii_alphanumeric() || c == b'_') {
            // Skip the whole identifier so an `r`/`b` inside one is never read as a literal prefix.
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                if is_prefixed_string(b, i) {
                    break;
                }
                i += 1;
            }
            if i < b.len() && is_prefixed_string(b, i) {
                i = skip_string(b, i, &mut line);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Byte ranges of complete Unicode identifiers outside comments and literals.
/// Literal skipping shares the comment scanner's Rust prefix and escape handling.
pub(crate) fn code_identifiers(src: &str, rust: bool) -> Vec<std::ops::Range<usize>> {
    static IDENTIFIER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[_\p{XID_Start}][_\p{XID_Continue}]*").expect("identifier pattern"));
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            i = src[i..].find('\n').map_or(b.len(), |n| i + n);
        } else if b[i..].starts_with(b"/*") {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if b[i] == b'"' || (rust && is_prefixed_string(b, i)) {
            i = skip_string(b, i, &mut line);
        } else if rust && b[i] == b'\'' {
            i = skip_char_or_lifetime(b, i);
        } else if b[i].is_ascii_alphabetic() || b[i] == b'_' || !b[i].is_ascii() {
            if let Some(identifier) = IDENTIFIER.find(&src[i..]) {
                let end = i + identifier.end();
                out.push(i..end);
                i = end;
            } else {
                i += src[i..].chars().next().map_or(1, char::len_utf8);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// One line of a block comment without its leading `*` decoration.
fn block_text(seg: &str) -> &str {
    let t = seg.trim();
    let t = t.strip_prefix('*').unwrap_or(t);
    t.strip_prefix('!').unwrap_or(t)
}

/// Whether a string literal with a prefix (`r"`, `r#"`, `b"`, `br"`, `br#"`, `c"`, `cr#"`) starts at
/// `i`, at the start of a token.
fn is_prefixed_string(b: &[u8], i: usize) -> bool {
    if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') {
        return false;
    }
    let mut j = i;
    if matches!(b.get(j), Some(b'b' | b'c')) {
        j += 1;
    }
    if b.get(j) == Some(&b'r') {
        j += 1;
        while b.get(j) == Some(&b'#') {
            j += 1;
        }
    }
    j > i && b.get(j) == Some(&b'"')
}

/// Index just past the string literal starting at `i` (prefix included); counts newlines.
fn skip_string(b: &[u8], mut i: usize, line: &mut usize) -> usize {
    let mut raw = false;
    while b.get(i).is_some_and(|c| *c == b'b' || *c == b'c') {
        i += 1;
    }
    if b.get(i) == Some(&b'r') {
        raw = true;
        i += 1;
    }
    let mut hashes = 0usize;
    while b.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    // Opening quote.
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\n' => {
                *line += 1;
                i += 1;
            }
            b'\\' if !raw => {
                if b.get(i + 1) == Some(&b'\n') {
                    *line += 1;
                }
                i += 2;
            }
            b'"' => {
                let closes = (0..hashes).all(|k| b.get(i + 1 + k) == Some(&b'#'));
                if closes {
                    return i + 1 + hashes;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    i
}

/// Index just past a character literal at `i`, or past the `'` of a lifetime or label.
fn skip_char_or_lifetime(b: &[u8], i: usize) -> usize {
    if b.get(i + 1) == Some(&b'\\') {
        // An escape: skip the escaped byte itself (it may be `'`), then up to the closing quote.
        let mut j = i + 3;
        while j < b.len() && b[j] != b'\'' && b[j] != b'\n' {
            j += 1;
        }
        return j + 1;
    }
    // A character literal: one (possibly multi-byte) character, then `'`.
    let mut j = i + 1;
    if j < b.len() {
        j += 1;
        while j < b.len() && (b[j] & 0xC0) == 0x80 {
            j += 1;
        }
        if b.get(j) == Some(&b'\'') {
            return j + 1;
        }
    }
    i + 1
}

/// The hits of one file's text under the built-in patterns. `rel` decides the comment syntax
/// (`.wgsl` or Rust).
pub fn scan_text(rel: &str, text: &str) -> Vec<Hit> {
    scan_text_with(rel, text, &Terms::default())
}

/// [`scan_text`] with the extra `terms`.
pub fn scan_text_with(rel: &str, text: &str, terms: &Terms) -> Vec<Hit> {
    let lines = if rel.ends_with(".wgsl") {
        wgsl_comments(text)
    } else {
        let mut all = rust_comments(text);
        all.extend(embedded_wgsl_comments(text));
        all.sort_by_key(|c| c.line);
        all
    };
    let mut hits = Vec::new();
    for c in lines {
        if c.text.starts_with("SPDX-License-Identifier:") {
            continue;
        }
        for (rule, matched) in match_line_with(&c.text, terms) {
            hits.push(Hit {
                path: rel.to_string(),
                line: c.line,
                rule,
                matched,
                text: c.text.clone(),
            });
        }
    }
    hits
}

/// One allowlist row.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Allow {
    /// Workspace-relative file path.
    pub path: String,
    /// The rule id.
    pub rule: String,
    /// A substring of the comment line.
    pub text: String,
    /// Why the line is a technical fact.
    pub reason: String,
}

#[derive(Debug, Default, Deserialize)]
struct AllowFile {
    #[serde(default)]
    allow: Vec<Allow>,
}

/// Parse the allowlist text. Every row needs a non-empty reason.
pub fn parse_allowlist(text: &str) -> Result<Vec<Allow>> {
    let file: AllowFile = toml::from_str(text).context("parsing the comment-lint allowlist")?;
    if let Some(bad) = file.allow.iter().find(|a| a.reason.trim().is_empty()) {
        anyhow::bail!(
            "{ALLOWLIST}: the row for {} ({}) has no reason",
            bad.path,
            bad.rule
        );
    }
    Ok(file.allow)
}

/// `hits` without the allowlisted ones, and the allowlist rows that matched nothing.
pub fn apply_allowlist(hits: Vec<Hit>, allow: &[Allow]) -> (Vec<Hit>, Vec<Allow>) {
    let mut used = vec![false; allow.len()];
    let kept = hits
        .into_iter()
        .filter(|h| {
            let mut allowed = false;
            for (k, a) in allow.iter().enumerate() {
                if a.path == h.path && a.rule == h.rule && h.text.contains(&a.text) {
                    used[k] = true;
                    allowed = true;
                }
            }
            !allowed
        })
        .collect();
    let stale = allow
        .iter()
        .zip(used)
        .filter(|(_, u)| !u)
        .map(|(a, _)| a.clone())
        .collect();
    (kept, stale)
}

/// The crate directory a path counts under for `--by-dir`: `crates/<name>`, `samples/<name>`,
/// `extensions/<name>`, the templates folder, or the first component.
pub fn group_of(rel: &str) -> String {
    let parts: Vec<&str> = rel.split('/').collect();
    match parts.as_slice() {
        ["crates", "regia_templates", "templates", ..] => "crates/regia_templates".into(),
        [
            top @ ("crates" | "samples" | "extensions" | "examples" | "fuzz"),
            name,
            _,
            ..,
        ] => {
            format!("{top}/{name}")
        }
        [first, ..] => (*first).to_string(),
        [] => String::new(),
    }
}

/// Files this check never reads: test inputs that pin text, and this module (its docs name the
/// vocabulary it rejects).
fn skipped(rel: &str) -> bool {
    crate::spdx::is_test_fixture(rel) || rel == "xtask/src/comment_lint.rs"
}

/// Scan the tree under `root`. Returns the hits after the allowlist and the stale allowlist rows.
pub fn scan(root: &Path, args: &Args) -> Result<(Vec<Hit>, Vec<Allow>)> {
    let terms = Terms::load(root)?;
    let mut hits = Vec::new();
    for rel in crate::spdx::files(root)? {
        if skipped(&rel) || (!args.path.is_empty() && !args.path.iter().any(|p| rel.starts_with(p.as_str())))
        {
            continue;
        }
        let path = root.join(&rel);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        hits.extend(
            scan_text_with(&rel, &text, &terms)
                .into_iter()
                .filter(|h| args.rule.is_empty() || args.rule.iter().any(|r| r == h.rule)),
        );
    }
    let allow_path = root.join(ALLOWLIST);
    let allow = match std::fs::read_to_string(&allow_path) {
        Ok(text) => parse_allowlist(&text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", allow_path.display())),
    };
    let (hits, mut stale) = apply_allowlist(hits, &allow);
    if !args.path.is_empty() || !args.rule.is_empty() {
        // A filtered run cannot tell a stale row from one outside the filter.
        stale.clear();
    }
    Ok((hits, stale))
}

/// Run the command; prints the report and returns the exit code.
pub fn run(root: &Path, args: &Args) -> Result<std::process::ExitCode> {
    let (hits, stale) = scan(root, args)?;
    if args.by_dir {
        let mut by: BTreeMap<String, usize> = BTreeMap::new();
        for h in &hits {
            *by.entry(group_of(&h.path)).or_default() += 1;
        }
        let mut rows: Vec<(String, usize)> = by.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (dir, n) in &rows {
            println!("{n:6}  {dir}");
        }
    } else {
        for h in &hits {
            println!("{h}");
        }
    }
    let mut by_rule: BTreeMap<&str, usize> = BTreeMap::new();
    for h in &hits {
        *by_rule.entry(h.rule).or_default() += 1;
    }
    let rules: Vec<String> = by_rule.iter().map(|(r, n)| format!("{r} {n}")).collect();
    for a in &stale {
        eprintln!(
            "comment-lint: stale allowlist row in {ALLOWLIST}: {} [{}] `{}`",
            a.path, a.rule, a.text
        );
    }
    if hits.is_empty() && stale.is_empty() {
        println!("comment-lint: ok");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    println!(
        "comment-lint: {} hit(s) ({}); comments say what the code does and why (docs/04-conventions.md § 16)",
        hits.len(),
        rules.join(", ")
    );
    Ok(if args.check {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_of(text: &str) -> Vec<&'static str> {
        match_line(text).into_iter().map(|(r, _)| r).collect()
    }

    #[test]
    fn process_narrative_is_a_hit() {
        for (line, rule) in [
            (
                "The maintainers' look call: in shot 3 every piece is behind the head.",
                "person",
            ),
            ("No budget row: a number for the lead.", "person"),
            ("lead decision on spec 56 § 12, ADR-5959", "person"),
            ("the lead runs that command on the real GPU.", "person"),
            ("Kept for the maintainer's tooling.", "person"),
            ("Owner rule 11-23: never upload logs.", "person"),
            ("owner-deferred until the pad arrives", "person"),
            ("Written by an AI in the first pass.", "tool"),
            (
                "(rev-audit-61 finding 1): output roots follow their layer",
                "review",
            ),
            ("lane v018-stalls: the stall keeps its length", "lane"),
            ("Shortcut registry (ADR-273 lane 7, gap I02)", "lane"),
            ("the number goes in the lane report.", "lane"),
            (
                "Fix lane (spec 28 § 10.5): every flush re-reads the consent.",
                "lane",
            ),
            ("(lane W-30, ADR-8323)", "lane"),
            ("Review finding 8: an asset reference survives a move.", "review"),
            ("H1 (audit sprint-audit-g-nav-determinism): the pattern", "review"),
            (
                "Test-gap audit (sprint 2026-10-21): paths no other test reaches.",
                "review",
            ),
            ("fail-before at the parent commit", "review"),
            ("We chose a ring buffer.", "decision"),
            ("This was decided in the call.", "decision"),
            ("Recorded on 2026-11-23.", "date"),
            ("Broke at commit 9fd179f422b9; fixed here.", "sha"),
            ("A main-loop stall since v0.5.1 keeps its length.", "release"),
            ("Added for the v0.8.0 gate.", "release"),
            ("Requested by a partner game for the alpha.", "people"),
            ("(corr-input-world): the cursor is clamped.", "review"),
            ("the merge resolution of integ-v048b kept both.", "review"),
            ("Tests named `finding_*` fail at the reviewed head.", "review"),
            ("Hashing on a shallow run is the brief item 4a.", "review"),
            ("(the 2026-10-08 soaks).", "date"),
            ("These fail on c79c9505b.", "sha"),
            ("Review of ADR-11739 (finding 2): an ask that expires", "review"),
            ("It was decided by the owner in the call.", "decision"),
        ] {
            assert!(
                rules_of(line).contains(&rule),
                "`{line}` should hit `{rule}`, got {:?}",
                rules_of(line)
            );
        }
    }

    #[test]
    fn sibling_history_is_not_third_party_attribution() {
        assert!(rules_of("Adapted from a sibling project, commit a123bcdef.").contains(&"sibling_source"));
        assert!(rules_of("Requirements: partner snapshot 1.").contains(&"sibling_source"));
        assert!(rules_of("Portions ported from Jolt Physics, MIT license.").is_empty());
    }

    #[test]
    fn code_senses_are_not_hits() {
        for line in [
            "`SKIP_PREDICTING_OWNER` broadcasts skip the owner of a predicted target only.",
            "SAFETY: `params` is live and only `Ngx::new` calls this, as its sole owner.",
            "FidelityFX SSSR (tag v1.1.4, commit c6efa6bf7f), ffx_sssr_classify_tiles.h, MIT.",
            "Needs `REGIA_STEAM_RUN_COMMIT=$(git rev-parse HEAD)`.",
            "How the adapter was chosen (`REGIA_GPU_INDEX`).",
            "The server tick it was decided at.",
            "The relay's join code for the owner's game socket.",
            "The files: `CLAUDE.md` and the Claude Code skills.",
            "Shares the N150's power budget with its GPU.",
            "Registered run-state types by name, with the registering owner (§ 2.6).",
            "The owner has authority over its replicated components.",
            "The owner can send input for this entity.",
            "Inputs from the owner are applied before the step.",
            "The owner approves (or denies) a member's ask.",
            "The owner confirms the session before inviting.",
            "`asked` (waiting for the owner), `planned` (the plan went out).",
            "Held with a preview until the owner approves (all or per item).",
            "Sends the ack to the owner client.",
            "Runs in 1000000 steps at most.",
            "Relevant exactly when its parent or owner-link target is relevant.",
            "The creating user too, not only the owner: an elevated file may be owned by Administrators.",
            "at a time, so the stream needs this lead to play without gaps.",
            "The follow goal: where the target's closest point is, plus `lead` meters.",
            "Start the blend-out `lead` seconds before the end.",
            "The lead-point miss, metres.",
            "Largest wall push a disc inside its own lane may get (m).",
            "lane count instead of every pair: two points whose f32 distance ties.",
            "outside this lane, so the double count stays.",
            "This item's side of the software range: this lane's place among the clusters.",
            "Each SIMD lane holds one cluster.",
            "lanes 0 to 3 hold the first row",
            "then (lane 0) the work-item count, one cull workgroup per item.",
            "a sample that would not move forward of the previous lane point is dropped.",
            "Files uploaded before the gate failed, in group order.",
            "The pinned BLAKE3 of the cooked bytes is 0x9fd179f422b9.",
            "A text line at a time; `\"2026-11-05T10:00:00Z\"` parses.",
            "The review panel lists findings by severity.",
            "Reviewer comments are stored as threads.",
            "Opus frames are 20 ms.",
            "A brief flash marks the hit.",
            "A region names its owner; an owner says *what* inside it.",
            "The first spawner lane ran (and reserved its entity id).",
            "Read the user's `.claude/skills/` folder.",
            "the v2 format moves the table.",
            "Format version 3 adds the field.",
            "a partner game's maps stream from this cache.",
            "offscreen PNG evidence per partner game effect + contact sheet + metrics.",
            "let leap = UNIX_EPOCH + secs; 2000-02-29",
            "`docs/evidence/xess/2026-11-14/windows-rtx3080ti/vulkan-memory-properties.txt`).",
            "The parity plates (`docs/evidence/parity/2026-10-07/`):",
            "Matches the partner sim's libm bits.",
            "The gate closes when the trigger leaves.",
        ] {
            assert!(rules_of(line).is_empty(), "`{line}` hit {:?}", match_line(line));
        }
    }

    #[test]
    fn private_terms_extend_their_rules() -> Result<()> {
        let terms = Terms::parse("# hosts\npeople host-alpha\ntool bot[0-9]?\n\npeople farm rig\n")?;
        let hits = |t: &str| -> Vec<&'static str> {
            match_line_with(t, &terms).into_iter().map(|(r, _)| r).collect()
        };
        assert_eq!(hits("Measured on host-alpha's card."), ["people"]);
        assert_eq!(hits("Drafted by bot4 in the first pass."), ["tool"]);
        assert_eq!(hits("The FARM RIG test ran it."), ["people"]);
        assert!(hits("a `.bot1` file and a path/host-alpha/x").is_empty());
        assert!(
            match_line("Measured on host-alpha's card.").is_empty(),
            "built-ins alone"
        );
        assert!(Terms::parse("person x\n").is_err(), "unknown rule");
        assert!(Terms::parse("people\n").is_err(), "no term");
        assert!(Terms::parse("people (\n").is_err(), "bad regex");
        Ok(())
    }

    #[test]
    fn rust_comments_skip_literals_and_nest() {
        let src = r####"// SPDX-License-Identifier: MPL-2.0
//! Crate docs.
const A: &str = "// not a comment, owner's rule";
const B: &str = r#"/* also not "a comment" */"#;
const C: char = '"';
const Q: (char, char) = ('\'', '\\'); // after quotes
fn f<'a>(x: &'a str) -> &'a str { x } // trailing
/* outer /* inner */ still outer
   * second line */
/// Item docs.
const D: &[u8] = br"// raw bytes";
let s = "multi
line"; // after a two-line string
"####;
        let got = rust_comments(src);
        let lines: Vec<(usize, &str)> = got.iter().map(|c| (c.line, c.text.as_str())).collect();
        assert_eq!(
            lines,
            [
                (1, "SPDX-License-Identifier: MPL-2.0"),
                (2, "Crate docs."),
                (6, "after quotes"),
                (7, "trailing"),
                (8, "outer /* inner */ still outer"),
                (9, "second line"),
                (10, "Item docs."),
                (13, "after a two-line string"),
            ]
        );
    }

    #[test]
    fn wgsl_comments_are_read() {
        let src = "// a\nfn f() { /* b\n c */ }\n";
        let got = wgsl_comments(src);
        let lines: Vec<(usize, &str)> = got.iter().map(|c| (c.line, c.text.as_str())).collect();
        assert_eq!(lines, [(1, "a"), (2, "b"), (3, "c")]);
    }

    #[test]
    fn scan_reports_path_line_and_rule() {
        let hits = scan_text(
            "crates/x/src/lib.rs",
            "// SPDX-License-Identifier: MPL-2.0\nfn f() {}\n// Per the owner, the limit stays at 4.\n",
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 3);
        assert_eq!(hits[0].rule, "person");
        assert_eq!(
            hits[0].to_string(),
            "crates/x/src/lib.rs:3: [person] `Per the owner`: Per the owner, the limit stays at 4."
        );
    }

    #[test]
    fn the_allowlist_drops_rows_and_reports_stale_ones() -> Result<()> {
        let allow = parse_allowlist(
            r#"
[[allow]]
path = "crates/x/src/lib.rs"
rule = "date"
text = "2026-01-01"
reason = "the fixture's expiry date"

[[allow]]
path = "crates/y/src/lib.rs"
rule = "sha"
text = "deadbeef1"
reason = "unused"
"#,
        )?;
        let hits = scan_text(
            "crates/x/src/lib.rs",
            "// Expires 2026-01-01.\n// Since 2026-02-02.\n",
        );
        assert_eq!(hits.len(), 2);
        let (kept, stale) = apply_allowlist(hits, &allow);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].line, 2);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].path, "crates/y/src/lib.rs");
        assert!(
            parse_allowlist("[[allow]]\npath = \"a\"\nrule = \"b\"\ntext = \"c\"\nreason = \" \"\n").is_err()
        );
        Ok(())
    }

    #[test]
    fn groups_are_crate_directories() {
        assert_eq!(group_of("crates/regia_net/src/lib.rs"), "crates/regia_net");
        assert_eq!(
            group_of("crates/regia_templates/templates/fps/src/main.rs"),
            "crates/regia_templates"
        );
        assert_eq!(group_of("samples/arena/src/main.rs"), "samples/arena");
        assert_eq!(group_of("xtask/src/main.rs"), "xtask");
    }

    #[test]
    fn every_rule_compiles_and_ids_are_unique() {
        assert_eq!(COMPILED.len(), RULES.len());
        assert!(ATTRIBUTION.is_some());
        assert!(EMBEDDED_WGSL.is_some());
        let mut ids: Vec<&str> = RULES.iter().map(|r| r.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), RULES.len());
        assert!(RULES.iter().all(|r| !r.what.is_empty()));
    }
    #[test]
    fn reversed_and_rewritten_sibling_attribution_is_rejected() {
        for text in [
            "A partner game's geometry code copied with unchanged arithmetic.",
            "Rewritten from a sibling project's offline tool.",
        ] {
            assert!(rules_of(text).contains(&"sibling_source"));
        }
        assert!(rules_of("Portions ported from Jolt Physics, MIT license.").is_empty());
    }

    #[test]
    fn kib_comment_lint_enforcement_embedded_wgsl_detects_narrative_and_allows_technical() {
        let src = r####"// SPDX-License-Identifier: MPL-2.0
//! Clean Rust module docs with bare ADR-12214 and spec 21 § 4 pointers.
// SAFETY: slice bounds are checked before indexing.

const NON_WGSL: &str = "// Per the owner, review finding 1";
const RAW_NON_WGSL: &str = r#"/* review finding 2; We chose X */"#;
const BYTE_WGSL: &[u8] = br#"@compute @workgroup_size(1) // review finding 1"#;
const COMMENT_ONLY_VEC: &str = "// mentions vec3<f32> in prose, review finding 1";

pub const SHADER_RAW: &str = r#"
struct Frame {
    view_proj: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> frame: Frame;
// Technical fact: reconstructs world position from post-projection depth.
// SAFETY: index is bounded by pool_slots().
// See ADR-12214 and Bridson & Hsu (2007).
// Each SIMD lane holds one particle; owner slot id in bits 0..8.
// (fixrev-22-k, review of fix-vfx1-determinism finding 1).
/* outer /* nested */ (review finding 2) */
// Per the owner, clamp radius to 4.0.
// We chose a ring buffer here.
// Tuned on 2026-11-23.
// Broken at commit 9fd179f422b9.
// Added for the v0.8.0 gate.
// The number goes in the lane report.
fn f() -> vec3<f32> { return vec3<f32>(0.0); }
"#;

pub const SHADER_ESCAPED: &str = "@compute @workgroup_size(1)\n// Technical note: bare ADR-12214\n// (review finding 3) stale tag\nfn main() {}";
"####;
        let hits = scan_text("crates/example/src/shaders.rs", src);
        let summary: Vec<(usize, &str)> = hits.iter().map(|h| (h.line, h.rule)).collect();
        assert_eq!(
            summary,
            vec![
                (19, "review"),
                (20, "review"),
                (21, "person"),
                (22, "decision"),
                (23, "date"),
                (24, "sha"),
                (25, "release"),
                (26, "lane"),
                (30, "review"),
            ],
            "unexpected hits: {hits:#?}"
        );
    }

    #[test]
    fn kib_comment_lint_enforcement_regia_vfx_shaders_contract() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let rel = "crates/regia_vfx/src/gpu/shaders.rs";
        let shaders = std::fs::read_to_string(root.join(rel))?;

        // Producer-to-consumer check: a planted narrative tag inside `COMMON` must be caught.
        let planted = shaders.replacen(
            "const MAX_EMITTERS: u32 = 4096u;",
            "// (fixrev-99-z, review finding 9)\nconst MAX_EMITTERS: u32 = 4096u;",
            1,
        );
        assert_ne!(planted, shaders, "planted marker must substitute");
        let planted_hits = scan_text(rel, &planted);
        assert!(
            planted_hits
                .iter()
                .any(|h| h.rule == "review" && h.text.contains("fixrev-99-z")),
            "embedded WGSL violation inside regia_vfx shaders.rs must be detected, got: {planted_hits:#?}"
        );

        // Actual file must be scanned (non-empty embedded WGSL comments), have zero narrative
        // violations, and carry none of the historical review tags.
        let extracted = embedded_wgsl_comments(&shaders);
        assert!(
            !extracted.is_empty(),
            "embedded_wgsl_comments must extract comments from regia_vfx shaders.rs"
        );
        let live_hits = scan_text(rel, &shaders);
        assert!(
            live_hits.is_empty(),
            "regia_vfx shaders.rs still has comment-lint hits: {live_hits:#?}"
        );
        for forbidden in [
            "fixrev-22-k",
            "review finding 1",
            "review finding 2",
            "determinism audit, finding 1",
        ] {
            assert!(
                !shaders.contains(forbidden),
                "regia_vfx shaders.rs still carries `{forbidden}`"
            );
        }
        Ok(())
    }

    #[test]
    fn kib_comment_lint_enforcement_gate_exit_codes_and_allowlist() -> Result<()> {
        let root = regia_test_utils::unique_temp_dir("kib_comment_lint_enforcement");
        let write = |rel: &str, text: &str| -> Result<()> {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().context("parent")?)?;
            std::fs::write(p, text)?;
            Ok(())
        };

        // 1. Clean Rust + embedded WGSL with technical, SAFETY, and bare ADR comments passes `--check`.
        write(
            "crates/regia_sample/src/shaders.rs",
            "// SPDX-License-Identifier: MPL-2.0\n\
             // SAFETY: buffer size matches layout::MAX_EMITTERS.\n\
             // See ADR-12214.\n\
             pub const S: &str = r#\"\n\
             @group(0) @binding(0) var<uniform> frame: vec4<f32>;\n\
             // Technical fact: clamps to [0, 1] (ADR-12214).\n\
             // SAFETY: uniform binding is always populated.\n\
             fn main() {}\n\
             \"#;\n",
        )?;
        assert_eq!(
            run(
                &root,
                &Args {
                    check: true,
                    ..Default::default()
                }
            )?,
            std::process::ExitCode::SUCCESS
        );

        // 2. Embedded WGSL narrative violation: report mode exits 0, `--check` exits non-zero.
        write(
            "crates/regia_sample/src/shaders.rs",
            "// SPDX-License-Identifier: MPL-2.0\n\
             pub const S: &str = r#\"\n\
             @group(0) @binding(0) var<uniform> frame: vec4<f32>;\n\
             // (review finding 1): keep clamping order.\n\
             fn main() {}\n\
             \"#;\n",
        )?;
        assert_eq!(
            run(&root, &Args::default())?,
            std::process::ExitCode::SUCCESS,
            "report mode must exit 0"
        );
        assert_eq!(
            run(
                &root,
                &Args {
                    check: true,
                    ..Default::default()
                }
            )?,
            std::process::ExitCode::FAILURE,
            "--check must fail on embedded WGSL violation"
        );

        // 3. Matching allowlist row suppresses the hit so `--check` passes.
        write(
            ALLOWLIST,
            "[[allow]]\n\
             path = \"crates/regia_sample/src/shaders.rs\"\n\
             rule = \"review\"\n\
             text = \"review finding 1\"\n\
             reason = \"pinned test fixture\"\n",
        )?;
        assert_eq!(
            run(
                &root,
                &Args {
                    check: true,
                    ..Default::default()
                }
            )?,
            std::process::ExitCode::SUCCESS,
            "allowlisted embedded WGSL hit must pass"
        );

        // 4. Stale allowlist refusal: once the violation is repaired, stale allowlist fails `--check`.
        write(
            "crates/regia_sample/src/shaders.rs",
            "// SPDX-License-Identifier: MPL-2.0\n\
             pub const S: &str = r#\"\n\
             @group(0) @binding(0) var<uniform> frame: vec4<f32>;\n\
             // Keep clamping order.\n\
             fn main() {}\n\
             \"#;\n",
        )?;
        assert_eq!(
            run(
                &root,
                &Args {
                    check: true,
                    ..Default::default()
                }
            )?,
            std::process::ExitCode::FAILURE,
            "stale allowlist row must fail --check"
        );

        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn kib_comment_lint_enforcement_preflight_ci_and_docs_enforce_check() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");

        // Preflight enforces `--check`.
        let steps = crate::preflight::plan(&crate::preflight::Scope::Workspace, false, false, "main");
        let step = steps
            .iter()
            .find(|s| s.name == "comment-lint")
            .context("preflight must include comment-lint step")?;
        assert_eq!(step.display(), "cargo xtask comment-lint --check");

        // CI workflow enforces `--check` and has no report-only `comment-lint` invocation.
        let ci = std::fs::read_to_string(root.join(".github/workflows/ci.yml"))?;
        let ci_lines: Vec<&str> = ci
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#') && l.contains("cargo xtask comment-lint"))
            .collect();
        assert!(
            !ci_lines.is_empty(),
            "ci.yml must invoke cargo xtask comment-lint"
        );
        for line in &ci_lines {
            assert!(
                line.contains("cargo xtask comment-lint --check"),
                "ci.yml must run comment-lint with --check, found: `{line}`"
            );
        }

        // Module doc comment in `xtask/src/comment_lint.rs` must not claim preflight runs report mode.
        let module_src = std::fs::read_to_string(root.join("xtask/src/comment_lint.rs"))?;
        let module_doc: String = module_src
            .lines()
            .map_while(|l| l.strip_prefix("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            module_doc.contains("cargo xtask comment-lint"),
            "the module doc is read"
        );
        assert!(
            !module_doc.contains("the report mode `preflight` runs"),
            "xtask/src/comment_lint.rs doc comment still claims preflight runs report mode"
        );
        Ok(())
    }

    #[test]
    fn kib_comment_lint_enforcement_embedded_wgsl_edge_cases_and_private_terms() -> Result<()> {
        // Multi-line nested WGSL block comment, Rust string line continuation, and private terms
        // inside an embedded WGSL shader string must report exact 1-based Rust file line numbers.
        let src = concat!(
            "// SPDX-License-Identifier: MPL-2.0\n",                       // 1
            "pub const CONT: &str = \"@compute @workgroup_size(1)\\n\\\n", // 2
            "    /* outer\\n\\\n",                                         // 3
            "       /* nested */\\n\\\n",                                  // 4
            "       (review finding 4) */\\n\\\n",                         // 5
            "    // Measured on host-alpha's card.\\n\\\n",                // 6
            "    fn main() {}\";\n",                                       // 7
            "pub const MULTI_BLOCK: &str = r#\"\n",                        // 8
            "struct S { v: vec4<f32> };\n",                                // 9
            "/* block line 1\n",                                           // 10
            "   /* nested */\n",                                           // 11
            "   review finding 7\n",                                       // 12
            "*/\n",                                                        // 13
            "\"#;\n",                                                      // 14
            "// Rust comment after shader: We chose 16.\n",                // 15
        );
        let terms = Terms::parse("people host-alpha\n")?;
        let hits = scan_text_with("crates/example/src/edge.rs", src, &terms);
        let summary: Vec<(usize, &str)> = hits.iter().map(|h| (h.line, h.rule)).collect();
        assert_eq!(
            summary,
            vec![(5, "review"), (6, "people"), (12, "review"), (15, "decision")],
            "unexpected hits: {hits:#?}"
        );
        Ok(())
    }
}
