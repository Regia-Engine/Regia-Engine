// SPDX-License-Identifier: MPL-2.0
//! The master plan's § 4 feature coverage matrix against the burn-down rule (ADR-11188): every row is
//! built, parked, or open with a named lane.
//!
//! The matrix is `docs/master-plan.md` § 4.1 to § 4.4 (`| Capability | Status | Version | Evidence / note |`).
//! A row's disposition is read from its cells:
//!
//! - **built**: the Status cell says `exists` (or `built`) and no open word; the Evidence cell is not empty.
//! - **parked**: the Status cell says `parked` and no open word; the row cites the ADR that parks it.
//! - **open**: the Status cell says `thin`, `planned`, `absent`, `unchecked` or `partial` (alone or beside
//!   `exists`). The Version and Evidence cells then name a lane (a backticked `v09-...` id), a documented
//!   behavior (the word "documented", a `book/` page and an ADR) or a parked part (the word "parked" and an
//!   ADR).
//!
//! Every ADR number a detail row cites must be a heading of `docs/decisions.md`: an ADR that is not on the
//! line is evidence of nothing. No capability may be listed twice, and the § 4.0 summary table has no blank
//! cell (`—` is its "none").
//!
//! The checker reads the cells. It cannot tell whether a backticked id is on the burn-down plan (that
//! list lives outside the repository) or whether an `exists` row was reviewed; those are the truth pass's
//! own checks, recorded row by row in ADR-11188.

use std::collections::BTreeSet;
use std::path::Path;

const OPEN_WORDS: [&str; 5] = ["thin", "planned", "absent", "unchecked", "partial"];
const BUILT_WORDS: [&str; 2] = ["exists", "built"];
const PARKED_WORD: &str = "parked";
const DETAIL_HEADER: [&str; 4] = ["Capability", "Status", "Version", "Evidence / note"];
const SUMMARY_HEADER: [&str; 7] = [
    "Area",
    "Exists",
    "Thin",
    "Planned (version)",
    "Absent",
    "Parked",
    "Unchecked",
];
const SECTION_HEADING: &str = "## 4. Feature coverage matrix";
const PLAN: &str = "docs/master-plan.md";
const DECISIONS: &str = "docs/decisions.md";
const ADR_PREFIX: &str = "ADR-";
/// The summary table's "none" mark.
const NONE: &str = "—";
const NO_DISPOSITION: &str = "name a lane (`v09-...`), a documented behavior (the word \"documented\", a \
     `book/` page and its ADR) or parked (the word \"parked\" and the ADR that parks it)";

/// One table row: the document line it is on, the `### ` heading it sits under, and its cells.
#[derive(Debug)]
struct Row {
    line: usize,
    section: String,
    cells: Vec<String>,
}

#[derive(Debug)]
struct Table {
    header: Vec<String>,
    rows: Vec<Row>,
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the xtask directory sits in the repository root")
}

/// The cells of one table line, trimmed.
fn split_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let body = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let body = body.strip_suffix('|').unwrap_or(body);
    body.split('|').map(|cell| cell.trim().to_owned()).collect()
}

fn is_separator(line: &str) -> bool {
    let cells = split_cells(line);
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let dashes = cell.trim_start_matches(':').trim_end_matches(':');
            !dashes.is_empty() && dashes.chars().all(|ch| ch == '-')
        })
}

/// The lines of `## 4. Feature coverage matrix` up to the next `## ` heading, with their 1-based document
/// line numbers.
fn section(plan: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = plan.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.trim() == SECTION_HEADING)
        .unwrap_or_else(|| panic!("{PLAN} has no `{SECTION_HEADING}` heading"));
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.starts_with("## "))
        .map_or(lines.len(), |offset| start + 1 + offset);
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(offset, line)| (start + offset + 1, *line))
        .collect()
}

/// The tables of a section, and a problem per table that has no `|---|` row under its header.
fn tables(lines: &[(usize, &str)]) -> (Vec<Table>, Vec<String>) {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    let mut heading = String::new();
    let mut index = 0;
    while index < lines.len() {
        if let Some(title) = lines[index].1.trim().strip_prefix("### ") {
            heading = heading_number(title);
        }
        if !lines[index].1.starts_with('|') {
            index += 1;
            continue;
        }
        let start = index;
        while index < lines.len() && lines[index].1.starts_with('|') {
            index += 1;
        }
        let block = &lines[start..index];
        if !block.get(1).is_some_and(|(_, text)| is_separator(text)) {
            problems.push(format!(
                "{PLAN}:{}: a table has no `|---|` row under its header",
                block[0].0
            ));
            continue;
        }
        out.push(Table {
            header: split_cells(block[0].1),
            rows: block[2..]
                .iter()
                .map(|(line, text)| Row {
                    line: *line,
                    section: heading.clone(),
                    cells: split_cells(text),
                })
                .collect(),
        });
    }
    (out, problems)
}

/// `4.1 Rendering and lighting` becomes `§ 4.1`.
fn heading_number(title: &str) -> String {
    let number = title.split_whitespace().next().unwrap_or("");
    format!("§ {number}")
}

/// The vocabulary words the Status cell uses, lowercased.
fn vocabulary_words(status: &str) -> Vec<String> {
    status
        .to_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| OPEN_WORDS.contains(word) || BUILT_WORDS.contains(word) || *word == PARKED_WORD)
        .map(str::to_owned)
        .collect()
}

/// A backticked lane id: `v`, digits, a dash, then lowercase ascii letters, digits and dashes.
fn is_lane(span: &str) -> bool {
    let Some(after_v) = span.strip_prefix('v') else {
        return false;
    };
    let digits = after_v.bytes().take_while(u8::is_ascii_digit).count();
    let Some(name) = after_v.get(digits..).and_then(|rest| rest.strip_prefix('-')) else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Whether any code span of `rest` is a lane id.
fn names_lane(rest: &str) -> bool {
    rest.split('`')
        .enumerate()
        .any(|(index, span)| index % 2 == 1 && is_lane(span))
}

fn skip_spaces(bytes: &[u8], at: usize) -> usize {
    let mut index = at;
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    index
}

/// The digits at `at`, when there are one to five of them.
fn take_number(text: &str, at: usize) -> Option<(u32, usize)> {
    let end = text[at..]
        .bytes()
        .position(|byte| !byte.is_ascii_digit())
        .map_or(text.len(), |offset| at + offset);
    if end == at || end - at > 5 {
        return None;
    }
    let number = text[at..end].parse().ok()?;
    Some((number, end))
}

/// Where the next number of an ADR list starts (`/` or `,`, spaces, an optional `ADR-`), if a list goes on.
fn list_continuation(text: &str, at: usize) -> Option<usize> {
    let mut index = skip_spaces(text.as_bytes(), at);
    index = match text.as_bytes().get(index)? {
        b'/' | b',' => index + 1,
        _ => return None,
    };
    index = skip_spaces(text.as_bytes(), index);
    if text[index..].starts_with(ADR_PREFIX) {
        index += ADR_PREFIX.len();
    }
    Some(index)
}

/// `ADR-39`, `ADR-39/40`, `ADR-863, 1110, 427`: every number of a list that starts with the prefix. A number
/// that a dash follows is a date and is not kept.
fn adr_numbers(text: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut at = 0;
    while let Some(found) = text[at..].find(ADR_PREFIX) {
        let digits_at = at + found + ADR_PREFIX.len();
        at = digits_at;
        let Some((first, first_end)) = take_number(text, digits_at) else {
            continue;
        };
        out.insert(first);
        let mut cursor = first_end;
        while let Some((number, end)) = list_continuation(text, cursor).and_then(|at| take_number(text, at)) {
            if text[end..].starts_with('-') {
                break;
            }
            out.insert(number);
            cursor = end;
        }
    }
    out
}

fn documents_behavior(lower: &str) -> bool {
    lower.contains("documented") && lower.contains("book/") && lower.contains("adr-")
}

fn is_parked(lower: &str) -> bool {
    lower.contains(PARKED_WORD) && lower.contains("adr-")
}

/// Every problem of one detail row, in the order the checker looks for them.
fn row_problems(row: &Row, adrs: &BTreeSet<u32>) -> Vec<String> {
    let [capability, status, version, evidence] = row.cells.as_slice() else {
        return vec![format!(
            "{PLAN}:{} ({}) {}: {} cells, expected {}",
            row.line,
            row.section,
            row.cells.first().map(String::as_str).unwrap_or(""),
            row.cells.len(),
            DETAIL_HEADER.len()
        )];
    };
    let place = format!("{PLAN}:{} ({}) {capability}", row.line, row.section);
    let mut out = Vec::new();
    let words = vocabulary_words(status);
    if words.is_empty() {
        out.push(format!(
            "{place}: the Status cell `{status}` is empty or not in the § 4 vocabulary (exists, thin, \
             planned, absent, parked, unchecked)"
        ));
    } else {
        let open = words.iter().any(|word| OPEN_WORDS.contains(&word.as_str()));
        let parked = words.iter().any(|word| word == PARKED_WORD);
        let rest = format!("{version} {evidence}");
        let lower = format!("{status} {rest}").to_lowercase();
        if open {
            if !names_lane(&rest) && !documents_behavior(&lower) && !is_parked(&lower) {
                out.push(format!(
                    "{place}: open (`{status}`) with no disposition; {NO_DISPOSITION}"
                ));
            }
        } else if parked {
            if !lower.contains("adr-") {
                out.push(format!("{place}: parked without the ADR that parks it"));
            }
        } else if evidence.is_empty() || evidence == NONE {
            out.push(format!("{place}: built (`{status}`) with an empty Evidence cell"));
        }
    }
    let cited = adr_numbers(&format!("{status} {version} {evidence}"));
    for number in cited.difference(adrs) {
        out.push(format!(
            "{place}: cites {ADR_PREFIX}{number}, which is not a heading of {DECISIONS}"
        ));
    }
    out
}

/// The problems of the § 4 matrix: its structure, then each summary cell, then each detail row.
fn problems(plan: &str, adrs: &BTreeSet<u32>) -> Vec<String> {
    let mut out = Vec::new();
    let (parsed, structural) = tables(&section(plan));
    out.extend(structural);
    let details: Vec<&Table> = parsed
        .iter()
        .filter(|table| table.header == DETAIL_HEADER)
        .collect();
    let summaries: Vec<&Table> = parsed
        .iter()
        .filter(|table| table.header == SUMMARY_HEADER)
        .collect();
    for summary in &summaries {
        for row in &summary.rows {
            let area = row.cells.first().map(String::as_str).unwrap_or("");
            if row.cells.len() != SUMMARY_HEADER.len() {
                out.push(format!(
                    "{PLAN}:{} ({}): {} cells, expected {}",
                    row.line,
                    row.section,
                    row.cells.len(),
                    SUMMARY_HEADER.len()
                ));
                continue;
            }
            for (column, cell) in row.cells.iter().enumerate().skip(1) {
                if cell.is_empty() {
                    out.push(format!(
                        "{PLAN}:{} ({}) {area}: column \"{}\" is empty; write `{NONE}` for none",
                        row.line, row.section, SUMMARY_HEADER[column]
                    ));
                }
            }
        }
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for table in &details {
        for row in &table.rows {
            let Some(capability) = row.cells.first() else {
                out.extend(row_problems(row, adrs));
                continue;
            };
            if !seen.insert(capability.as_str()) {
                out.push(format!(
                    "{PLAN}:{} ({}) {capability}: listed a second time",
                    row.line, row.section
                ));
                continue;
            }
            out.extend(row_problems(row, adrs));
        }
    }
    out
}

/// How many Capability tables and how many summary tables § 4 has.
fn table_counts(plan: &str) -> (usize, usize) {
    let (parsed, _) = tables(&section(plan));
    let details = parsed
        .iter()
        .filter(|table| table.header == DETAIL_HEADER)
        .count();
    let summaries = parsed
        .iter()
        .filter(|table| table.header == SUMMARY_HEADER)
        .count();
    (details, summaries)
}

/// The numbers of every `## ADR-<n>:` heading.
fn adr_headings(decisions: &str) -> BTreeSet<u32> {
    decisions
        .lines()
        .filter_map(|line| line.strip_prefix("## ADR-"))
        .filter_map(|rest| rest.split_once(':'))
        .filter_map(|(number, _)| number.trim().parse().ok())
        .collect()
}

/// A repository file, or the reason it cannot be read.
fn read_repo(relative: &str) -> String {
    std::fs::read_to_string(repo_root().join(relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"))
}

#[test]
fn matrix_cells_have_a_disposition() {
    let adrs = adr_headings(&read_repo(DECISIONS));
    let plan = read_repo(PLAN);
    let (details, summaries) = table_counts(&plan);
    assert_eq!(
        (details, summaries),
        (4, 1),
        "{PLAN} § 4 has {details} Capability table(s) and {summaries} summary table(s); expected 4 \
         (§ 4.1 to § 4.4) and 1 (§ 4.0)"
    );
    let found = problems(&plan, &adrs);
    assert!(
        found.is_empty(),
        "{PLAN} § 4 has {} problem(s) (ADR-11188):\n  {}",
        found.len(),
        found.join("\n  ")
    );
}

/// Suffixes of a file a row may cite by bare name (`shading_model.rs`).
const BARE_SUFFIXES: [&str; 3] = ["rs", "wgsl", "md"];
/// Suffixes of a file a row may cite by path.
const PATH_SUFFIXES: [&str; 7] = ["rs", "wgsl", "md", "toml", "py", "sh", "html"];

/// The files and directories below `dir`, relative to the root, with `/` separators and a trailing `/` on a
/// directory. Symlinks and the root's `target` and `.git` are not followed.
fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            let name = entry.file_name();
            if dir == root && (name == "target" || name == ".git") {
                continue;
            }
            out.push(format!("{}/", relative(&path, root)));
            walk(root, &path, out);
        } else {
            out.push(relative(&path, root));
        }
    }
}

fn relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn has_suffix(text: &str, suffixes: &[&str]) -> bool {
    text.rsplit_once('.')
        .is_some_and(|(_, extension)| suffixes.contains(&extension))
}

fn is_plain_path(span: &str) -> bool {
    !span.is_empty()
        && span
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '-'))
}

/// The digits of a spec-number citation (`specs/13`), when the code span is one.
fn spec_digits(span: &str) -> Option<String> {
    let digits: String = span
        .strip_prefix("specs/")?
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// The repository paths an Evidence cell cites: code spans that are a source or doc file, a directory, or a spec
/// number (`specs/13`). A generated or project file (`.ron`, a pak entry) is not a repository path.
fn cited_paths(evidence: &str) -> Vec<String> {
    evidence
        .split('`')
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, span)| span)
        .filter(|span| is_plain_path(span))
        .filter_map(|span| {
            if let Some(digits) = spec_digits(span) {
                return Some(format!("docs/specs/{digits}-"));
            }
            let file = if span.contains('/') {
                has_suffix(span, &PATH_SUFFIXES)
            } else {
                has_suffix(span, &BARE_SUFFIXES)
            };
            if !span.ends_with('/') && !file {
                return None;
            }
            Some(span.to_owned())
        })
        .collect()
}

/// Whether a cited path is in the tree: exactly, as a path suffix (a row may cite `frame/oit_gpu.rs` without the
/// crate), or, for a spec number, as the spec page's prefix.
fn path_exists(candidate: &str, paths: &[String]) -> bool {
    paths.iter().any(|path| {
        path == candidate
            || path.ends_with(&format!("/{candidate}"))
            || (candidate.ends_with('-') && path.starts_with(candidate))
    })
}

/// Every detail row whose Evidence cell cites a repository path that is not in the tree.
fn path_problems(plan: &str, paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let (parsed, _) = tables(&section(plan));
    for table in parsed.iter().filter(|table| table.header == DETAIL_HEADER) {
        for row in &table.rows {
            let Some(evidence) = row.cells.get(3) else {
                continue;
            };
            let capability = row.cells.first().map(String::as_str).unwrap_or("");
            for candidate in cited_paths(evidence) {
                if !path_exists(&candidate, paths) {
                    out.push(format!(
                        "{PLAN}:{} ({}) {capability}: cites `{candidate}`, which is not in the tree",
                        row.line, row.section
                    ));
                }
            }
        }
    }
    out
}

/// The matrix's own rule for evidence ("a file, crate or ADR"): every repository path a detail row cites is in
/// the tree.
#[test]
fn matrix_evidence_paths_exist() {
    let found = path_problems(&read_repo(PLAN), &repository_paths());
    assert!(
        found.is_empty(),
        "{PLAN} § 4 cites {} repository path(s) that are not in the tree:\n  {}",
        found.len(),
        found.join("\n  ")
    );
}

fn repository_paths() -> Vec<String> {
    let root = repo_root();
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

#[cfg(test)]
mod parser_tests {
    use super::*;

    /// A small § 4: the summary table on lines 5 to 7, the detail table's header on lines 11 and 12, and
    /// the detail rows from line 13.
    fn plan(rows: &[&str]) -> String {
        let mut text = String::from(
            "## 4. Feature coverage matrix\n\n### 4.0 Summary by area\n\n\
             | Area | Exists | Thin | Planned (version) | Absent | Parked | Unchecked |\n\
             |---|---|---|---|---|---|---|\n\
             | Rendering | Forward PBR | Visibility buffer | Water (v0.4.0) | Ocean | — | — |\n\n\
             ### 4.1 Rendering and lighting\n\n\
             | Capability | Status | Version | Evidence / note |\n|---|---|---|---|\n",
        );
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        text.push_str("\n## 5. Performance plan\n");
        text
    }

    fn adrs() -> BTreeSet<u32> {
        [1u32, 39, 40, 863, 1110].into_iter().collect()
    }

    #[test]
    fn every_disposition_passes() {
        let plan = plan(&[
            "| Built | exists | — | `shading_model.rs`, ADR-1 |",
            "| Built, off | built, off by default (ADR-1) | v0.4.0 | N17 |",
            "| Built and parked | exists; small lights parked (ADR-1) | — | `regia_2d` |",
            "| Parked | parked | — | project ruling, ADR-1 |",
            "| Open, lane | thin | v0.4.0 | lane `v09-water-outline-lakes` |",
            "| Open, documented | absent | — | documented in `book/user-guide/2d.md` (ADR-1) |",
            "| Open, parked part | L2 exists, L3 absent | v1.2 | L3 is parked by the owner (ADR-1) |",
        ]);
        assert_eq!(problems(&plan, &adrs()), Vec::<String>::new());
    }

    #[test]
    fn every_empty_disposition_fails_and_names_its_row() {
        let plan = plan(&[
            "| Empty | — | — | — |",
            "| Unknown | half done | v0.3.x | nobody looked |",
            "| No evidence | exists | — | — |",
            "| No lane | absent | v0.3.x (b) | the runtime has no exposure |",
            "| No ruling | parked | — | — |",
            "| Branch ADR | thin | — | lane `v09-small-rows`; ADR-1350 |",
            "| Duplicate | exists | — | `a.rs` |",
            "| Duplicate | exists | — | `b.rs` |",
        ]);
        let found = problems(&plan, &adrs());
        let vocabulary =
            "is empty or not in the § 4 vocabulary (exists, thin, planned, absent, parked, unchecked)";
        assert_eq!(
            found,
            [
                format!("docs/master-plan.md:13 (§ 4.1) Empty: the Status cell `—` {vocabulary}"),
                format!("docs/master-plan.md:14 (§ 4.1) Unknown: the Status cell `half done` {vocabulary}"),
                "docs/master-plan.md:15 (§ 4.1) No evidence: built (`exists`) with an empty Evidence cell"
                    .to_owned(),
                format!(
                    "docs/master-plan.md:16 (§ 4.1) No lane: open (`absent`) with no disposition; \
                     {NO_DISPOSITION}"
                ),
                "docs/master-plan.md:17 (§ 4.1) No ruling: parked without the ADR that parks it".to_owned(),
                "docs/master-plan.md:18 (§ 4.1) Branch ADR: cites ADR-1350, which is not a heading of \
                 docs/decisions.md"
                    .to_owned(),
                "docs/master-plan.md:20 (§ 4.1) Duplicate: listed a second time".to_owned(),
            ]
        );
    }

    #[test]
    fn lane_ids_have_one_shape() {
        for lane in [
            "v09-small-rows",
            "v08-vl-grid-and-entry-hitch",
            "v1-alpha-burndown-plan",
        ] {
            assert!(names_lane(&format!("lane `{lane}`")), "{lane}");
        }
        for not_a_lane in [
            "v0.2.11",
            "v09",
            "v09-",
            "v09_small_rows",
            "regia_2d",
            "RenderProfile::x",
            "v09-Frame-Debugger",
        ] {
            assert!(!names_lane(&format!("`{not_a_lane}`")), "{not_a_lane}");
        }
        assert!(!names_lane("no code span: v09-small-rows"));
        assert!(names_lane("`x.rs` and `v09-small-rows`"));
    }

    #[test]
    fn every_number_of_an_adr_list_is_checked() {
        let numbers = adr_numbers("ADR-039/040 series, ADR-863, 1110, 427 and ADR-1; ADR-2033, 2026-11-05");
        assert_eq!(
            numbers,
            [1u32, 39, 40, 863, 1110, 427, 2033].into_iter().collect()
        );
        assert_eq!(
            adr_numbers("ADR-273 / 274, ADR-280 and ADR-1034, 1350"),
            [273u32, 274, 280, 1034, 1350].into_iter().collect()
        );
        assert_eq!(adr_numbers("ADR- and 123456: no citation"), BTreeSet::new());
    }

    #[test]
    fn summary_cells_and_table_structure_are_checked() {
        let plan = plan(&["| Built | exists | — | `a.rs` |"]);
        let blank = plan.replace("| Ocean | — | — |", "| Ocean |  | — |");
        assert_eq!(
            problems(&blank, &adrs()),
            ["docs/master-plan.md:7 (§ 4.0) Rendering: column \"Parked\" is empty; write `—` for none"]
        );
        let headerless = plan.replace("| Capability | Status | Version | Evidence / note |\n", "");
        assert_eq!(
            problems(&headerless, &adrs()),
            ["docs/master-plan.md:11: a table has no `|---|` row under its header"]
        );
        assert_eq!(table_counts(&plan), (1, 1));
        assert_eq!(table_counts(&headerless), (0, 1));
    }

    #[test]
    #[should_panic(expected = "docs/master-plan.md has no `## 4. Feature coverage matrix` heading")]
    fn a_plan_without_the_matrix_heading_is_an_error() {
        let _ = section("## 3. The version ladder\n\nno matrix here\n");
    }

    #[test]
    fn a_dangling_citation_needs_the_real_heading() {
        let decisions =
            "## ADR-1: one\nbody\n## ADR-039: padded\n## ADR-2002: sdk\n### not a heading: ADR-7\n";
        assert_eq!(adr_headings(decisions), [1u32, 39, 2002].into_iter().collect());
        let plan = plan(&[
            "| Built | exists | — | `a.rs`, ADR-2002 |",
            "| Stale | exists | — | ADR-1333 |",
        ]);
        assert_eq!(
            problems(&plan, &adr_headings(decisions)),
            [
                "docs/master-plan.md:14 (§ 4.1) Stale: cites ADR-1333, which is not a heading of docs/decisions.md"
            ]
        );
    }

    #[test]
    fn evidence_paths_are_the_source_and_doc_files_a_row_cites() {
        let cited = cited_paths(
            "`shading_model.rs`, `regia_animation/src/foot_ik.rs`, `specs/13`, `tsr/`, `crates/x/`, \
             `docs/formats/x.md`, `frame/oit_gpu.rs`, `tests/obj_import_edges.rs`, `docs/perf-log.md`, \
             `specs/water.md`, `specs/22-tier2.md`",
        );
        assert_eq!(
            cited,
            [
                "shading_model.rs",
                "regia_animation/src/foot_ik.rs",
                "docs/specs/13-",
                "tsr/",
                "crates/x/",
                "docs/formats/x.md",
                "frame/oit_gpu.rs",
                "tests/obj_import_edges.rs",
                "docs/perf-log.md",
                "specs/water.md",
                "docs/specs/22-",
            ]
        );
        for not_a_path in [
            "`extensions.ron`",
            "`.fracture.ron`",
            "`config/xr.ron`",
            "`physical-camera`",
            "`RenderProfile::x`",
            "`ui_designer*.rs`",
            "`lane/sprint-perf-6`",
            "`integ/v0129`",
            "`regia_2d`",
            "`v0.2.11`",
            "`regia_animation::motion_matching`",
            "`specs/x`",
            "``",
        ] {
            assert!(cited_paths(not_a_path).is_empty(), "{not_a_path}");
        }
        assert!(cited_paths("no code span: frame/gone.rs").is_empty());

        let paths = [
            "crates/regia_render/src/shading_model.rs",
            "crates/regia_animation/src/foot_ik.rs",
            "docs/specs/13-renderer.md",
            "crates/regia_render/src/tsr/",
            "docs/perf-log.md",
        ]
        .map(str::to_owned);
        for candidate in [
            "shading_model.rs",
            "regia_animation/src/foot_ik.rs",
            "docs/specs/13-",
            "tsr/",
            "docs/perf-log.md",
        ] {
            assert!(path_exists(candidate, &paths), "{candidate}");
        }
        for missing in ["gone.rs", "docs/specs/99-", "tsr", "nope/", "docs/gone.md"] {
            assert!(!path_exists(missing, &paths), "{missing}");
        }
    }

    #[test]
    fn a_cited_path_that_left_the_tree_names_its_row() {
        let plan = plan(&[
            "| Built | exists | — | `a.rs`, ADR-1 |",
            "| Moved | exists | — | `frame/moved.rs` and `specs/99` |",
        ]);
        assert_eq!(
            path_problems(
                &plan,
                &[
                    "crates/x/src/a.rs".to_owned(),
                    "docs/specs/13-renderer.md".to_owned()
                ]
            ),
            [
                "docs/master-plan.md:14 (§ 4.1) Moved: cites `frame/moved.rs`, which is not in the tree",
                "docs/master-plan.md:14 (§ 4.1) Moved: cites `docs/specs/99-`, which is not in the tree",
            ]
        );
    }
}
