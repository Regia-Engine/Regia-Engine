// SPDX-License-Identifier: MPL-2.0
//! The specs' deferred lists against the burn-down rule (ADR-12425): every deferred row carries a lane, an
//! ADR that is on the line, or a park.
//!
//! A spec's deferred list is the body of a heading whose title says so: "Out of scope" (with or without
//! "/ follow-ups", "(later)", "(deferred)"), "Not in scope", version-scoped "known limits" headings, "Not yet",
//! "Scope after v1", "Parked", "Excluded on iOS", "Goals and non-goals" (from its "Non-goals" paragraph on)
//! and "... (not built here)". The body runs to the next heading of any level, so a "### Provenance" or
//! "### As built" subsection under a deferred list is not walked.
//!
//! Outside the deferred lists, a block that carries a deferral label is walked the same way: a paragraph or
//! list item that says "Not built", "Not built yet", "Not yet built", "Not implemented", "PLANNED, not built",
//! "remains deferred" (and its other verb forms), or that starts with a "Deferred" label. The rows of a
//! labeled lead-in ("Not built yet; each is a v0.5.x gap:") are labeled statements too.
//!
//! A row is a list item (with its continuation lines), a table data row or a paragraph; outside the deferred
//! lists, tables are skipped. Code fences are skipped everywhere. A paragraph that ends with a colon and is
//! followed by a list or a table is that list's lead-in: it is not a row of a deferred list, and the rows
//! under it inherit its citations (the ADR of "Built after the first version (ADR-2648):" covers the
//! bullets under it).
//!
//! A row's disposition is read from its text:
//!
//! - a lane: a backticked id such as `v09-net-replay-rest-a`;
//! - an ADR that is a heading of `docs/decisions.md` (`## ADR-12425:`). An ADR that is not on the line is
//!   evidence of nothing and is reported on its own;
//! - a park: the word "parked".
//!
//! The checker reads text. It cannot verify whether a tracking identifier exists (identifiers are not listed in
//! the repository), and it does not judge whether a cited ADR settles the row (ADR-12425).
//! row by row.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

/// `docs/specs`, relative to the repository root.
const SPECS: &str = "docs/specs";
/// The decision log whose `## ADR-<n>:` headings make an ADR "on the line".
const DECISIONS: &str = "docs/decisions.md";
/// The walk must still find the deferred lists: fewer than this means the reader lost them.
const MIN_DEFERRED_SECTIONS: usize = 40;
/// The same floor for the labeled deferral statements outside the deferred lists.
const MIN_LABELED_STATEMENTS: usize = 20;
/// What a row without a disposition must name.
const NO_DISPOSITION: &str = "name a lane (a backticked `v09-...` id), an ADR that is a heading of \
     `docs/decisions.md`, or say \"parked\"";
/// How many characters of a row's text a finding quotes.
const QUOTE: usize = 140;

/// Where a row comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A `- `, `* `, `+ ` or `12. ` item with its continuation lines.
    List,
    /// A data row of a table.
    Table,
    /// A block of lines that is neither.
    Paragraph,
    /// A paragraph that ends with a colon and leads a list or a table.
    LeadIn,
}

/// The citations of a text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Cites {
    /// Backticked lane ids.
    lanes: Vec<String>,
    /// Every `ADR-<n>` number, on the line or not.
    adrs: Vec<u32>,
    /// The word "parked".
    parked: bool,
}

impl Cites {
    fn of(text: &str) -> Self {
        Self {
            lanes: code_spans(text)
                .filter(|span| is_lane(span))
                .map(str::to_owned)
                .collect(),
            adrs: adr_numbers(text),
            parked: has_parked(text),
        }
    }

    fn any(&self) -> bool {
        !self.lanes.is_empty() || !self.adrs.is_empty() || self.parked
    }
}

/// One row of a spec, outside code fences.
#[derive(Debug)]
struct Row {
    /// 1-based line of the spec.
    line: usize,
    kind: Kind,
    /// The row's lines joined with one space.
    text: String,
    /// The position, in the same `Vec`, of the lead-in whose citations this row inherits.
    lead_in: Option<usize>,
}

/// A heading and its body, up to the next heading of any level.
#[derive(Debug)]
struct Section {
    /// 1-based line of the heading.
    line: usize,
    title: String,
    /// The body's lines outside code fences, each with its 1-based line.
    body: Vec<(usize, String)>,
}

/// What the walk found, and every row that fails the rule.
#[derive(Debug, Default)]
struct Report {
    /// Spec files read.
    files: usize,
    /// Sections whose title makes them a deferred list.
    deferred_sections: usize,
    /// Rows inside the deferred lists (lead-ins not counted).
    deferred_rows: usize,
    /// Labeled deferral statements outside the deferred lists.
    labeled_statements: usize,
    /// Empty when every row carries a disposition.
    problems: Vec<String>,
}

/// Whether a heading's title makes its body a deferred list. A leading section number (`12.`, `4.1`) is
/// not part of the title.
fn is_deferred_title(title: &str) -> bool {
    let title = title
        .trim()
        .trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == '.')
        .trim_start()
        .to_ascii_lowercase();
    title.contains("out of scope")
        || title.contains("not in scope")
        || title.contains("scope after v1")
        || title.contains("goals and non-goals")
        || title.contains("not built here")
        || title.starts_with("parked")
        || title.starts_with("not yet")
        || title.starts_with("excluded on ")
        || title
            .strip_prefix("not in v")
            .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_ascii_digit()))
}

/// The title of an ATX heading line (one to six `#` and a space), or `None`.
fn heading_title(line: &str) -> Option<&str> {
    let hashes = line.len() - line.trim_start_matches('#').len();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &line[hashes..];
    rest.starts_with([' ', '\t']).then(|| rest.trim())
}

/// The headings of a spec, each with the lines up to the next heading of any level. A line inside a ```
/// fence (the fence lines included) is neither a heading nor part of a body.
fn sections(text: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    let mut fence = false;
    for (index, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        if let Some(title) = heading_title(line) {
            out.push(Section {
                line: index + 1,
                title: title.to_owned(),
                body: Vec::new(),
            });
            continue;
        }
        if let Some(section) = out.last_mut() {
            section.body.push((index + 1, line.to_owned()));
        }
    }
    out
}

/// The length of a list marker at the start of `text` (`- `, `* `, `+ `, `12. `), or `None`.
fn list_marker(text: &str) -> Option<usize> {
    let trimmed = text.trim_start();
    let offset = text.len() - trimmed.len();
    let bytes = trimmed.as_bytes();
    let marker = match bytes.first()? {
        b'-' | b'*' | b'+' => 1,
        b'0'..=b'9' => {
            let digits = 1 + bytes[1..].iter().take_while(|byte| byte.is_ascii_digit()).count();
            if bytes.get(digits) != Some(&b'.') {
                return None;
            }
            digits + 1
        }
        _ => return None,
    };
    match bytes.get(marker) {
        Some(b' ') | Some(b'\t') => Some(offset + marker + 1),
        _ => None,
    }
}

/// Whether `line` continues the list item or paragraph above it.
fn is_continuation(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with("```")
        && !line.starts_with('|')
        && list_marker(line).is_none()
}

fn is_separator(line: &str) -> bool {
    let cells: Vec<&str> = line.trim().trim_matches('|').split('|').collect();
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let dashes = cell.trim().trim_start_matches(':').trim_end_matches(':');
            !dashes.is_empty() && dashes.chars().all(|ch| ch == '-')
        })
}

/// The rows of a body, in order, with each list's lead-in marked.
fn rows(body: &[(usize, String)]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let mut index = 0;
    while index < body.len() {
        let (line, text) = &body[index];
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            index += 1;
            continue;
        }
        if text.starts_with('|') {
            let start = index;
            while index < body.len() && body[index].1.starts_with('|') {
                index += 1;
            }
            let block = &body[start..index];
            // A table with a `|---|` row under its header: that pair is not two rows.
            let first = if block.len() >= 2 && is_separator(&block[1].1) {
                2
            } else {
                0
            };
            for (number, row) in block.iter().skip(first) {
                rows.push(Row {
                    line: *number,
                    kind: Kind::Table,
                    text: row.trim().to_owned(),
                    lead_in: None,
                });
            }
            continue;
        }
        // A list item's text starts after its marker.
        let (kind, first) = match list_marker(text) {
            Some(marker) => (Kind::List, text[marker..].trim()),
            None => (Kind::Paragraph, trimmed),
        };
        let mut parts = vec![first.to_owned()];
        index += 1;
        while index < body.len() && is_continuation(&body[index].1) {
            parts.push(body[index].1.trim().to_owned());
            index += 1;
        }
        rows.push(Row {
            line: *line,
            kind,
            text: parts.join(" "),
            lead_in: None,
        });
    }
    mark_lead_ins(rows)
}

/// A paragraph that ends with a colon and is followed by a list or a table is that list's lead-in. The
/// consecutive list and table rows under it point at it; a paragraph ends its reach.
fn mark_lead_ins(mut rows: Vec<Row>) -> Vec<Row> {
    let lead_ins: Vec<bool> = (0..rows.len())
        .map(|position| {
            rows[position].kind == Kind::Paragraph
                && rows[position].text.ends_with(':')
                && rows
                    .get(position + 1)
                    .is_some_and(|next| matches!(next.kind, Kind::List | Kind::Table))
        })
        .collect();
    let mut lead_in: Option<usize> = None;
    for (position, (row, is_lead_in)) in rows.iter_mut().zip(lead_ins).enumerate() {
        if is_lead_in {
            row.kind = Kind::LeadIn;
            row.lead_in = None;
            lead_in = Some(position);
        } else if row.kind == Kind::Paragraph {
            lead_in = None;
        } else {
            row.lead_in = lead_in;
        }
    }
    rows
}

/// The code spans of a text: the odd pieces between backticks.
fn code_spans(text: &str) -> impl Iterator<Item = &str> {
    text.split('`')
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, span)| span)
}

/// A lane id: `v`, one or two digits, a dash, then lowercase ascii letters, digits and dashes.
fn is_lane(span: &str) -> bool {
    let Some(after_v) = span.strip_prefix('v') else {
        return false;
    };
    let digits = after_v.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 2 {
        return false;
    }
    after_v
        .get(digits..)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

/// The numbers of every `ADR-<n>` of a text (one to five digits).
fn adr_numbers(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("ADR-") {
        rest = &rest[at + "ADR-".len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if (1..=5).contains(&digits)
            && !rest[digits..].starts_with(|ch: char| ch.is_ascii_digit())
            && let Ok(number) = rest[..digits].parse()
        {
            out.push(number);
        }
        rest = &rest[digits..];
    }
    out
}

/// Whether the text says "parked" (as a word, any case).
fn has_parked(text: &str) -> bool {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("parked"))
}

/// The numbers of the `## ADR-<n>:` headings of the decision log.
fn adr_headings(decisions: &str) -> BTreeSet<u32> {
    decisions
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("## ADR-")?;
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let after = rest.get(digits..)?;
            after
                .starts_with(':')
                .then(|| rest[..digits].parse().ok())
                .flatten()
        })
        .collect()
}

fn labeled() -> &'static Regex {
    static LABELED: OnceLock<Regex> = OnceLock::new();
    LABELED.get_or_init(|| {
        Regex::new(
            r"\b(?:Not built yet|Not yet built|Not built|Not implemented|PLANNED, not built)\b|\b(?:remains?|remained|stay|stays|are|is|were|was|been)\s+deferred\b",
        )
        .expect("the labeled-statement pattern is a constant")
    })
}

fn deferred_label_start() -> &'static Regex {
    static START: OnceLock<Regex> = OnceLock::new();
    START.get_or_init(|| {
        Regex::new(r"^(?:[-*+]|\d+\.)?\s*[*_]{0,2}(?:Deferred|Deferrals)\b")
            .expect("the deferred-label pattern is a constant")
    })
}

/// Whether a block carries a deferral label. Straight double quotes and code spans are not labels: a
/// sentence about the "Not built" paragraph of another section says "Not built" without being one.
fn is_labeled(text: &str) -> bool {
    let bare = strip_quoted_and_code(text);
    labeled().is_match(&bare) || deferred_label_start().is_match(&bare)
}

fn strip_quoted_and_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' || ch == '`' {
            for inner in chars.by_ref() {
                if inner == ch {
                    break;
                }
            }
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Every ADR a text cites is a heading of the decision log; one that is not is a finding.
fn check_adrs(
    file: &str,
    what: &str,
    line: usize,
    text: &str,
    headings: &BTreeSet<u32>,
    problems: &mut Vec<String>,
) {
    for adr in &Cites::of(text).adrs {
        if !headings.contains(adr) {
            problems.push(format!(
                "{file}:{line}: {what} cites ADR-{adr}, which is not a heading of {DECISIONS}"
            ));
        }
    }
}

/// Check one row against the rule; a failing row adds its finding.
fn check_row(
    file: &str,
    what: &str,
    line: usize,
    text: &str,
    inherited: Option<&Cites>,
    headings: &BTreeSet<u32>,
    problems: &mut Vec<String>,
) {
    if !Cites::of(text).any() && !inherited.is_some_and(Cites::any) {
        let quote: String = text.chars().take(QUOTE).collect();
        let ellipsis = if text.chars().count() > QUOTE { "…" } else { "" };
        problems.push(format!(
            "{file}:{line}: {what} without a disposition: \"{quote}{ellipsis}\"; {NO_DISPOSITION}"
        ));
    }
    check_adrs(file, what, line, text, headings, problems);
}

/// The body of "Goals and non-goals" from its "Non-goals" paragraph on: the goals above it are not deferred.
fn non_goals_body(body: &[(usize, String)]) -> Vec<(usize, String)> {
    let start = body
        .iter()
        .position(|(_, line)| line.trim_start().starts_with("Non-goals"))
        .unwrap_or(body.len());
    body[start..].to_vec()
}

/// Walk one deferred list.
fn walk_deferred_list(file: &str, body: &[(usize, String)], headings: &BTreeSet<u32>, report: &mut Report) {
    let rows = rows(body);
    for row in &rows {
        if row.kind == Kind::LeadIn {
            // A lead-in without citations hands nothing down; its rows then carry their own.
            check_adrs(
                file,
                "deferred-list lead-in",
                row.line,
                &row.text,
                headings,
                &mut report.problems,
            );
            continue;
        }
        report.deferred_rows += 1;
        let inherited = row.lead_in.map(|at| Cites::of(&rows[at].text)).filter(Cites::any);
        check_row(
            file,
            "deferred row",
            row.line,
            &row.text,
            inherited.as_ref(),
            headings,
            &mut report.problems,
        );
    }
}

/// Walk the labeled deferral statements of a section that is not a deferred list.
fn walk_labeled_statements(
    file: &str,
    body: &[(usize, String)],
    headings: &BTreeSet<u32>,
    report: &mut Report,
) {
    let rows = rows(body);
    let labeled: Vec<bool> = rows.iter().map(|row| is_labeled(&row.text)).collect();
    for (at, row) in rows.iter().enumerate() {
        if row.kind == Kind::Table {
            continue;
        }
        let under_a_labeled_lead_in = row.lead_in.is_some_and(|lead| labeled[lead]);
        if !labeled[at] && (row.kind == Kind::LeadIn || !under_a_labeled_lead_in) {
            continue;
        }
        report.labeled_statements += 1;
        if row.kind == Kind::LeadIn {
            check_adrs(
                file,
                "labeled statement",
                row.line,
                &row.text,
                headings,
                &mut report.problems,
            );
            continue;
        }
        let inherited = row
            .lead_in
            .map(|lead| Cites::of(&rows[lead].text))
            .filter(Cites::any);
        check_row(
            file,
            "labeled statement",
            row.line,
            &row.text,
            inherited.as_ref(),
            headings,
            &mut report.problems,
        );
    }
}

/// Walk every spec. `files` holds `(path relative to the repository root, text)`.
fn walk(files: &[(String, String)], headings: &BTreeSet<u32>) -> Report {
    let mut report = Report::default();
    for (file, text) in files {
        report.files += 1;
        for section in sections(text) {
            let is_non_goals = section.title.to_ascii_lowercase().contains("goals and non-goals");
            if is_deferred_title(&section.title) {
                report.deferred_sections += 1;
                let body = if is_non_goals {
                    std::borrow::Cow::Owned(non_goals_body(&section.body))
                } else {
                    std::borrow::Cow::Borrowed(section.body.as_slice())
                };
                walk_deferred_list(file, &body, headings, &mut report);
            } else {
                walk_labeled_statements(file, &section.body, headings, &mut report);
            }
        }
    }
    if report.deferred_sections < MIN_DEFERRED_SECTIONS {
        report.problems.push(format!(
            "the walk found {} deferred lists under {SPECS}; fewer than {MIN_DEFERRED_SECTIONS} means the reader lost them",
            report.deferred_sections
        ));
    }
    if report.labeled_statements < MIN_LABELED_STATEMENTS {
        report.problems.push(format!(
            "the walk found {} labeled deferral statements under {SPECS}; fewer than {MIN_LABELED_STATEMENTS} means the reader lost them",
            report.labeled_statements
        ));
    }
    report
}

/// Every `docs/specs/*.md`, sorted by file name, and the files that could not be read.
fn read_specs(root: &Path) -> (Vec<(String, String)>, Vec<String>) {
    let dir = root.join(SPECS);
    let mut paths: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .collect(),
        Err(error) => return (Vec::new(), vec![format!("{}: {error}", dir.display())]),
    };
    paths.sort();
    let mut files = Vec::new();
    let mut problems = Vec::new();
    for path in paths {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(&path) {
            Ok(text) => files.push((rel, text)),
            Err(error) => problems.push(format!("{rel}: {error}")),
        }
    }
    (files, problems)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the xtask directory sits in the repository root")
        .to_path_buf()
}

#[test]
fn deferred_rows_have_a_disposition() {
    let root = repo_root();
    let (files, mut problems) = read_specs(&root);
    let decisions = fs::read_to_string(root.join(DECISIONS)).unwrap_or_default();
    if decisions.is_empty() {
        problems.push(format!("{DECISIONS}: could not be read"));
    }
    let headings = adr_headings(&decisions);
    let report = walk(&files, &headings);
    println!(
        "deferred lists: {} sections, {} rows; labeled deferral statements outside them: {}; \
         spec files: {}; ADR headings: {}",
        report.deferred_sections,
        report.deferred_rows,
        report.labeled_statements,
        report.files,
        headings.len()
    );
    let found = report.problems.len();
    problems.extend(report.problems);
    for problem in &problems {
        println!("{problem}");
    }
    println!("rows that fail the rule: {found}");
    assert!(
        problems.is_empty(),
        "{} finding(s) under {SPECS} (a deferred row or labeled statement without a disposition, an ADR that is not on the line, or a walk that lost the lists):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "\
# 10 — A spec

## 1. Built

- A bullet that says **Not built yet** inside a built section.

## 2. Out of scope

- No reverse playback.
- Own-stream recording: lane `v09-net-replay-rest-a`.
- Shipping to consoles is parked.
- Nothing else (ADR-99999).

## 3. Out of scope / follow-ups

Built after the first pass (ADR-2648):

- One.
- Two.

Still open:

- Three.

## 4. Later

Not built: everything (old baseline).

### 4.1 Provenance

- <https://example.invalid/one>
- <https://example.invalid/two>

```ron
## 5. Out of scope
- a fence is not a list
```

## 5. Goals and non-goals

Goals:

1. First.

Non-goals in v0.8: internet play; relays.

| Item | Status |
|---|---|
| Theme bindings | built (ADR-7724) |
| Measured row heights | stays out |

## 6. Notes

The § 4 paragraph above is superseded by ADR-1234. It replaces the \"Not built\" paragraph.

## 7. Limits and out of scope

Ladders are static; no lateral movement.

## 8. Status

Not built yet; each is a gap, not a change of intent:

- Sub-pixel text: lane `v09-runtime-ui-mobile`.
- A touch inertia check.
";

    fn headings(n: &[u32]) -> BTreeSet<u32> {
        n.iter().copied().collect()
    }

    fn walk_spec() -> Vec<String> {
        let mut problems = walk(
            &[("docs/specs/10-a.md".to_owned(), SPEC.to_owned())],
            &headings(&[2648, 1234, 7724]),
        )
        .problems;
        problems.sort();
        problems
    }

    fn says(problems: &[String], finding: &str) -> bool {
        let found: Vec<&str> = problems
            .iter()
            .map(String::as_str)
            .filter(|problem| problem.starts_with(finding))
            .collect();
        if found.len() == 1 {
            true
        } else {
            eprintln!("expected one finding starting with {finding:?}, found {found:?}");
            false
        }
    }

    #[test]
    fn deferred_titles_are_the_titled_lists() {
        for title in [
            "12. Out of scope",
            "Out of scope / follow-ups",
            "Out of scope (deferred)",
            "Out of scope (later rungs)",
            "Limits and out of scope",
            "Determinism, performance, platforms, out of scope",
            "8. Not in scope",
            "17. Not in v0.8 (known limits)",
            "Scope after v1",
            "Parked (owner to place, listed for architecture awareness)",
            "9. Not yet",
            "11. Excluded on iOS",
            "1. Goals and non-goals",
            "Visibility buffer by default: what it needs (not built here)",
        ] {
            assert!(is_deferred_title(title), "{title}");
        }
        for title in [
            "6. Spawn, despawn and out-of-scope timing",
            "12.1 Canvas finish (ADR-9970, v0.6.0 Stage 2 follow-up)",
            "16. As built: the deferred items (ADR-7216)",
            "3.2 Types (only what is not built; the built types are in § 1.1)",
            "4. Risks and non-goals",
            "Not in general",
            "Switching modes later",
        ] {
            assert!(!is_deferred_title(title), "{title}");
        }
    }

    #[test]
    fn a_section_ends_at_the_next_heading_of_any_level() {
        let found = sections(SPEC);
        let titles: Vec<&str> = found.iter().map(|section| section.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "10 — A spec",
                "1. Built",
                "2. Out of scope",
                "3. Out of scope / follow-ups",
                "4. Later",
                "4.1 Provenance",
                "5. Goals and non-goals",
                "6. Notes",
                "7. Limits and out of scope",
                "8. Status",
            ]
        );
        let later = &found[4];
        assert_eq!((later.line, later.title.as_str()), (25, "4. Later"));
        let lines: Vec<usize> = later.body.iter().map(|(line, _)| *line).collect();
        assert_eq!(lines, [26, 27, 28]);
        // The fenced `## 5. Out of scope` is neither a heading nor a body line, and neither are the fence lines.
        let provenance = &found[5];
        let lines: Vec<usize> = provenance.body.iter().map(|(line, _)| *line).collect();
        assert_eq!(lines, [30, 31, 32, 33, 38]);
    }

    #[test]
    fn rows_are_items_table_rows_and_paragraphs() {
        let found = sections(SPEC);
        let listed = rows(&found[2].body);
        assert_eq!(
            listed.iter().map(|row| (row.kind, row.line)).collect::<Vec<_>>(),
            [
                (Kind::List, 9),
                (Kind::List, 10),
                (Kind::List, 11),
                (Kind::List, 12),
            ]
        );
        assert_eq!(
            listed[1].text,
            "Own-stream recording: lane `v09-net-replay-rest-a`."
        );
        assert!(listed.iter().all(|row| row.lead_in.is_none()));

        let body = vec![
            (1, "- First line".to_owned()),
            (2, "  continued here".to_owned()),
            (3, "".to_owned()),
            (4, "1. Numbered".to_owned()),
            (5, "2. Another".to_owned()),
            (6, "".to_owned()),
            (7, "2026 was a year. This line is a paragraph.".to_owned()),
            (8, "| a | b |".to_owned()),
            (9, "|---|---|".to_owned()),
            (10, "| c | d |".to_owned()),
            (11, "| no | header |".to_owned()),
            (12, "- An item".to_owned()),
            (13, "a lazy continuation line".to_owned()),
        ];
        let rows = rows(&body);
        assert_eq!(
            rows.iter()
                .map(|row| (row.kind, row.line, row.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (Kind::List, 1, "First line continued here"),
                (Kind::List, 4, "Numbered"),
                (Kind::List, 5, "Another"),
                (Kind::Paragraph, 7, "2026 was a year. This line is a paragraph."),
                (Kind::Table, 10, "| c | d |"),
                (Kind::Table, 11, "| no | header |"),
                (Kind::List, 12, "An item a lazy continuation line"),
            ]
        );
    }

    #[test]
    fn a_colon_paragraph_is_the_lead_in_of_the_list_under_it() {
        let found = sections(SPEC);
        let listed = rows(&found[3].body);
        assert_eq!(
            listed
                .iter()
                .map(|row| (row.kind, row.text.as_str(), row.lead_in))
                .collect::<Vec<_>>(),
            [
                (Kind::LeadIn, "Built after the first pass (ADR-2648):", None),
                (Kind::List, "One.", Some(0)),
                (Kind::List, "Two.", Some(0)),
                (Kind::LeadIn, "Still open:", None),
                (Kind::List, "Three.", Some(3)),
            ]
        );
        // A table takes a lead-in too, and a paragraph ends the reach of the one above it.
        let body = vec![
            (1, "Rows (ADR-2648):".to_owned()),
            (2, "| a | b |".to_owned()),
            (3, "|---|---|".to_owned()),
            (4, "| c | d |".to_owned()),
            (5, "- after the table".to_owned()),
            (6, "".to_owned()),
            (7, "A paragraph: not a lead-in.".to_owned()),
            (8, "".to_owned()),
            (9, "- alone".to_owned()),
        ];
        let rows = rows(&body);
        assert_eq!(
            rows.iter().map(|row| row.lead_in).collect::<Vec<_>>(),
            [None, Some(0), Some(0), None, None]
        );
    }

    #[test]
    fn goals_are_not_deferred_rows() {
        let found = sections(SPEC);
        let body = non_goals_body(&found[6].body);
        assert_eq!(body.len(), 7);
        assert!(body[0].1.starts_with("Non-goals"));
        assert_eq!(non_goals_body(&found[2].body).len(), 0);
    }

    #[test]
    fn citations_are_lanes_adrs_and_parks() {
        assert!(is_lane("v09-net-replay-rest-a"));
        assert!(is_lane("v08-po-design-editor-01"));
        assert!(is_lane("v1-alpha"));
        for span in [
            "lane", "v09", "v-09", "v09-", "v09_Net", "v0.9", "v123-abc", "09-abc", "v09-a_b",
        ] {
            assert!(!is_lane(span), "{span}");
        }
        assert_eq!(
            adr_numbers("built (ADR-7724, ADR-041); ADR-123456 is too long, ADR- is none"),
            vec![7724, 41]
        );
        let cites = Cites::of("Open: `v09-small-rows`, parked by ADR-10625.");
        assert_eq!(cites.lanes, ["v09-small-rows"]);
        assert_eq!(cites.adrs, [10625]);
        assert!(cites.parked && cites.any());
        assert!(Cites::of("PARKED").parked);
        assert!(!Cites::of("a parking lot; unparked").parked);
        assert!(!Cites::of("nothing to cite").any());
    }

    #[test]
    fn labels_are_capitalized_or_verb_forms_not_quotes_or_code() {
        assert!(is_labeled("Not built: everything in this spec."));
        assert!(is_labeled("- **Not built.** Writing the map into a BVH."));
        assert!(is_labeled(
            "Not built yet; each is a v0.5.x gap, not a change of intent:"
        ));
        assert!(is_labeled(
            "Rig posing in the viewport remain deferred pending their specs."
        ));
        assert!(is_labeled(
            "- *Deferred.* Shadow-view culling beyond the sun's cascades."
        ));
        assert!(is_labeled("`regia gen run` is PLANNED, not built."));
        assert!(is_labeled("**Deferrals (h):** the rest."));
        for text in [
            "It replaces the \"Not built\" paragraph.",
            "A masked draw whose variant `is not built yet` draws with the standard surface.",
            "the LOD variant is not built yet draws",
            "deferred inserts publish in query order",
            "the deferrals of § 4 (h)",
        ] {
            assert!(!is_labeled(text), "{text}");
        }
        assert_eq!(
            strip_quoted_and_code("say \"Not built\" and `code` and it's fine"),
            "say   and   and it's fine"
        );
    }

    #[test]
    fn the_walk_reports_each_row_that_fails() {
        let problems = walk_spec();
        for finding in [
            "docs/specs/10-a.md:9: deferred row without a disposition: \"No reverse playback.\"",
            "docs/specs/10-a.md:12: deferred row cites ADR-99999, which is not a heading of docs/decisions.md",
            "docs/specs/10-a.md:23: deferred row without a disposition: \"Three.\"",
            "docs/specs/10-a.md:45: deferred row without a disposition: \"Non-goals in v0.8: internet play; relays.\"",
            "docs/specs/10-a.md:50: deferred row without a disposition: \"| Measured row heights | stays out |\"",
            "docs/specs/10-a.md:58: deferred row without a disposition: \"Ladders are static; no lateral movement.\"",
            "docs/specs/10-a.md:5: labeled statement without a disposition",
            "docs/specs/10-a.md:27: labeled statement without a disposition: \"Not built: everything (old baseline).\"",
            "docs/specs/10-a.md:65: labeled statement without a disposition: \"A touch inertia check.\"",
            "the walk found 4 deferred lists under docs/specs; fewer than 40 means the reader lost them",
            "the walk found 5 labeled deferral statements under docs/specs; fewer than 20 means the reader lost them",
        ] {
            assert!(says(&problems, finding), "{finding}");
        }
        assert_eq!(problems.len(), 11, "{problems:#?}");
    }

    #[test]
    fn a_dispositioned_spec_walks_clean() {
        let spec = "\
# 11 — Another

## 1. Out of scope

- No reverse playback (ADR-12425).
- Console release is parked (ADR-10625).

## 2. As built

The § 1 rows stay as they are (ADR-12425).
";
        let report = walk(
            &[("docs/specs/11-a.md".to_owned(), spec.to_owned())],
            &headings(&[12425, 10625]),
        );
        assert_eq!(report.deferred_sections, 1);
        assert_eq!(report.deferred_rows, 2);
        assert_eq!(report.labeled_statements, 0);
        assert!(
            report
                .problems
                .iter()
                .all(|problem| problem.starts_with("the walk found")),
            "{:?}",
            report.problems
        );

        let many: Vec<(String, String)> = (0..MIN_DEFERRED_SECTIONS)
            .map(|n| {
                (
                    format!("docs/specs/{n}.md"),
                    "# S\n\n## Out of scope\n\nBuilt or parked (ADR-12425):\n\n- One.\n- Two.\n".to_owned(),
                )
            })
            .chain((0..MIN_LABELED_STATEMENTS).map(|n| {
                (
                    format!("docs/specs/l{n}.md"),
                    "# S\n\n## Notes\n\nNot built: a row that names `v09-small-rows`.\n".to_owned(),
                )
            }))
            .collect();
        let report = walk(&many, &headings(&[12425]));
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.deferred_sections, MIN_DEFERRED_SECTIONS);
        assert_eq!(report.deferred_rows, 2 * MIN_DEFERRED_SECTIONS);
        assert_eq!(report.labeled_statements, MIN_LABELED_STATEMENTS);
    }

    #[test]
    fn adr_headings_are_the_log_s_headings() {
        let decisions = "## ADR-1: One\nDate: x\n\n## ADR-2345: Many\n### ADR-9: not a heading\n## ADR-: none\n## ADR-12x: no colon\n- ADR-77: a list line\n## ADR-3nolabel\n";
        assert_eq!(adr_headings(decisions), headings(&[1, 2345]));
    }

    #[test]
    fn heading_lines_need_a_space_after_the_hashes() {
        assert_eq!(heading_title("## 2. Out of scope"), Some("2. Out of scope"));
        assert_eq!(heading_title("####### seven"), None);
        assert_eq!(heading_title("#hashtag"), None);
        assert_eq!(heading_title("plain text"), None);
        assert_eq!(heading_title("#"), None);
    }

    #[test]
    fn table_separators_and_markers() {
        assert!(is_separator("|---|---|"));
        assert!(is_separator("|:---:| ---: |"));
        assert!(!is_separator("| Item | Status |"));
        assert_eq!(list_marker("  - item"), Some(4));
        assert_eq!(list_marker("12. item"), Some(4));
        assert_eq!(list_marker("*Status: proposed*"), None);
        assert_eq!(list_marker("**Bold** start"), None);
        assert_eq!(list_marker("2026 was"), None);
    }
}
