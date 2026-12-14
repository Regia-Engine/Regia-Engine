// SPDX-License-Identifier: MPL-2.0
//! Book-listing consistency checks for `book/COVERAGE.md` and `book/SUMMARY.md` (spec 96).
//!
//! Each `configurator.contract_*` agent method has one row in the COVERAGE § 2 method table, and
//! `agents/configurator-contracts.md` (H1 "Product viewer contracts (agents)") is linked once from
//! SUMMARY: a second entry is a stale duplicate.

use std::fs;

use regia_test_utils::book::workspace_root;

/// Data rows (not separators) of a markdown table that contain `needle`.
fn table_rows_containing<'a>(text: &'a str, needle: &str) -> Vec<&'a str> {
    text.lines()
        .filter(|line| {
            line.starts_with('|') && !line[1..].trim_start().starts_with('-') && line.contains(needle)
        })
        .collect()
}

#[test]
fn configurator_contract_methods_have_exactly_one_coverage_row() {
    let coverage_path = workspace_root().join("book/COVERAGE.md");
    let coverage = fs::read_to_string(&coverage_path)
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", coverage_path.display()));
    for method in ["`configurator.contract_check`", "`configurator.contract_schema`"] {
        let rows = table_rows_containing(&coverage, method);
        assert_eq!(
            rows.len(),
            1,
            "{method} appears in {} COVERAGE rows, expected exactly 1:\n{}",
            rows.len(),
            rows.join("\n")
        );
    }
}

#[test]
fn configurator_contracts_page_is_linked_once_from_summary() {
    let summary_path = workspace_root().join("book/SUMMARY.md");
    let summary = fs::read_to_string(&summary_path)
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", summary_path.display()));
    let links: Vec<&str> = summary
        .lines()
        .filter(|line| line.contains("](agents/configurator-contracts.md)"))
        .collect();
    assert_eq!(
        links.len(),
        1,
        "agents/configurator-contracts.md is linked {} times from SUMMARY, expected exactly 1:\n{}",
        links.len(),
        links.join("\n")
    );
}

/// Splits a table row into trimmed cells; an escaped `\|` stays inside its cell, as Markdown and
/// the other readers of `book/COVERAGE.md` read it.
fn row_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut out = Vec::new();
    let mut cell = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '|' => out.push(std::mem::take(&mut cell).trim().to_string()),
            _ => cell.push(c),
        }
    }
    out.push(cell.trim().to_string());
    out
}

/// Whether `row` is a table's delimiter row (`|---|---|`).
fn is_delimiter(row: &[String]) -> bool {
    !row.is_empty()
        && row
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':')))
}

/// The line as table cells when it is a table row (it starts with `|` and has a cell).
fn table_row(line: &str) -> Option<Vec<String>> {
    line.trim_start()
        .starts_with('|')
        .then(|| row_cells(line))
        .filter(|row| !row.is_empty())
}

/// Every data row of every table of `text` as `(1-based line, header cells, row cells)`. A table
/// opens with a header row followed by its delimiter row and runs to the next line that is not a
/// table row.
fn tables(text: &str) -> Vec<(usize, Vec<String>, Vec<String>)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    // The header cells of the open table; empty while no table is open.
    let mut header: Vec<String> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let Some(row) = table_row(line) else {
            header.clear();
            continue;
        };
        if is_delimiter(&row) {
            continue;
        }
        let next_is_delimiter = lines
            .get(index + 1)
            .and_then(|next| table_row(next))
            .is_some_and(|next| is_delimiter(&next));
        if header.is_empty() {
            if next_is_delimiter {
                header = row;
            }
        } else {
            out.push((index + 1, header.clone(), row));
        }
    }
    out
}

/// The first backticked code of `cell`, trimmed.
fn first_code(cell: &str) -> Option<&str> {
    cell.split('`')
        .nth(1)
        .map(str::trim)
        .filter(|code| !code.is_empty())
}

/// The first `[..](target)` link target of `cell`.
fn first_link(cell: &str) -> Option<&str> {
    let rest = &cell[cell.find("](")? + 2..];
    rest.find(')').map(|end| rest[..end].trim())
}

/// The page of a link target, without its fragment (`a.md#one` and `a.md#two` are one page).
fn page_of(target: &str) -> &str {
    let target = target.split_whitespace().next().unwrap_or_default();
    let page = target.strip_prefix("./").unwrap_or(target);
    page.split('#').next().unwrap_or_default()
}

/// The pages (without fragments) of every `[..](target)` link of `text`, in order.
fn link_pages(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("](") {
        let after = &rest[at + 2..];
        let Some(end) = after.find(')') else { break };
        let page = page_of(after[..end].trim());
        if !page.is_empty() && !page.contains("://") {
            out.push(page);
        }
        rest = &after[end + 1..];
    }
    out
}

/// Whether `text` names `token` as a whole token: each match has no letter or digit next to it
/// (`Smart Object` is not a naming of `Smart Objects`).
fn names_token(text: &str, token: &str) -> bool {
    let word = |c: char| c.is_alphanumeric();
    text.match_indices(token).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + token.len()..].chars().next();
        before.is_none_or(|c| !word(c)) && after.is_none_or(|c| !word(c))
    })
}

fn read_book_file(root: &std::path::Path, rel: &str) -> String {
    let path = root.join("book").join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()))
}

/// KI-TD-020: a table of `book/COVERAGE.md` does not list the same row twice. Contributors append to the
/// shared tables in parallel, so one merge can bring a row that another one already added; the
/// reader sees two rows and no test said so. Only a verbatim repeat is a duplicate here: two rows
/// with the same key and different text are two claims, and this test does not judge them.
#[test]
fn no_coverage_table_repeats_a_row_verbatim() {
    let root = workspace_root();
    let coverage = read_book_file(&root, "COVERAGE.md");
    let mut seen: std::collections::BTreeMap<(Vec<String>, Vec<String>), Vec<usize>> =
        std::collections::BTreeMap::new();
    for (line, header, row) in tables(&coverage) {
        seen.entry((header, row)).or_default().push(line);
    }
    let repeats: Vec<String> = seen
        .iter()
        .filter(|(_, lines)| lines.len() > 1)
        .map(|((header, row), lines)| {
            format!(
                "under `{}` on lines {lines:?}: {}",
                header.join(" | "),
                row.join(" | ")
            )
        })
        .collect();
    assert!(
        repeats.is_empty(),
        "book/COVERAGE.md lists a row more than once (delete the extra line):\n{}",
        repeats.join("\n")
    );
}

/// KI-TD-020: the extension-method table maps one method to one page once. A second row for the
/// same method and page (with or without a section fragment) is a duplicate listing; a method
/// documented on two different pages keeps two rows.
#[test]
fn an_extension_method_has_one_row_per_page() {
    let root = workspace_root();
    let coverage = read_book_file(&root, "COVERAGE.md");
    let mut seen: std::collections::BTreeMap<(String, String), Vec<usize>> =
        std::collections::BTreeMap::new();
    for (line, header, row) in tables(&coverage) {
        if header.first().map(String::as_str) != Some("Extension method") {
            continue;
        }
        let (Some(method), Some(target)) = (
            row.first().and_then(|c| first_code(c)),
            row.last().and_then(|c| first_link(c)),
        ) else {
            continue;
        };
        seen.entry((method.to_string(), page_of(target).to_string()))
            .or_default()
            .push(line);
    }
    let repeats: Vec<String> = seen
        .iter()
        .filter(|(_, lines)| lines.len() > 1)
        .map(|((method, page), lines)| format!("`{method}` -> {page} on lines {lines:?}"))
        .collect();
    assert!(
        repeats.is_empty(),
        "book/COVERAGE.md lists an extension method twice for one page:\n{}",
        repeats.join("\n")
    );
}

/// KI-TD-020: `book/SUMMARY.md` lists every page once. The same page under two titles (the old
/// one and its rename) is a stale duplicate, and a page listed in two lists shows twice in the
/// sidebar.
#[test]
fn every_book_page_is_listed_once_from_summary() {
    let root = workspace_root();
    let summary = read_book_file(&root, "SUMMARY.md");
    let mut seen: std::collections::BTreeMap<&str, Vec<usize>> = std::collections::BTreeMap::new();
    for (line, text) in summary.lines().enumerate() {
        let trimmed = text.trim_start();
        let item = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| {
                let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
                trimmed
                    .get(digits..)
                    .filter(|_| digits > 0)
                    .and_then(|rest| rest.strip_prefix(". "))
            });
        for page in link_pages(item.unwrap_or_default()) {
            seen.entry(page).or_default().push(line + 1);
        }
    }
    let repeats: Vec<String> = seen
        .iter()
        .filter(|(_, lines)| lines.len() > 1)
        .map(|(page, lines)| format!("{page} on lines {lines:?}"))
        .collect();
    assert!(
        repeats.is_empty(),
        "book/SUMMARY.md lists a page more than once (delete the extra line):\n{}",
        repeats.join("\n")
    );
}

/// KI-TD-019: the five older panels (`Cameras`, `SmartObjects`, `SmartObjectDef`,
/// `MotionMatching`, `Mode2d`) each have an editor-guide page of their own: a row in the page
/// table of the editor guide that links an existing page naming the panel's tab, and no row in
/// the table of panels with no page.
#[test]
fn the_older_panels_have_an_editor_guide_page() {
    let root = workspace_root();
    let guide = read_book_file(&root, "user-guide/editor-guide/index.md");
    let rows = tables(&guide);
    let page_header: &[&str] = &["Panel variant", "Tab", "Page"];
    let exempt_header: &[&str] = &["Panel variant", "Why it has no page of its own"];
    let header_is =
        |header: &[String], want: &[&str]| header.iter().map(String::as_str).eq(want.iter().copied());
    for want in [page_header, exempt_header] {
        assert!(
            rows.iter().any(|(_, header, _)| header_is(header, want)),
            "the editor guide has no table headed {want:?}"
        );
    }
    let mut documented = Vec::new();
    for variant in [
        "Cameras",
        "SmartObjects",
        "SmartObjectDef",
        "MotionMatching",
        "Mode2d",
    ] {
        let name = format!("`{variant}`");
        let own: Vec<&(usize, Vec<String>, Vec<String>)> = rows
            .iter()
            .filter(|(_, header, row)| {
                header_is(header, page_header) && row.first().map(String::as_str) == Some(name.as_str())
            })
            .collect();
        assert!(
            !own.is_empty(),
            "`Panel::{variant}` has no row in the page table of the editor guide"
        );
        let exempted = rows
            .iter()
            .filter(|(_, header, row)| {
                header_is(header, exempt_header) && row.first().map(String::as_str) == Some(name.as_str())
            })
            .count();
        assert_eq!(
            exempted, 0,
            "`Panel::{variant}` is still listed as having no page"
        );
        for (_, _, row) in &own {
            let tab = row.get(1).map_or("", String::as_str);
            let target = row.last().and_then(|cell| first_link(cell)).unwrap_or_default();
            let page = root.join("book/user-guide/editor-guide").join(page_of(target));
            let text = std::fs::read_to_string(&page)
                .unwrap_or_else(|err| panic!("cannot read {} (the `{variant}` row): {err}", page.display()));
            assert!(
                !tab.is_empty() && names_token(&text, tab),
                "{} does not name its tab `{tab}`",
                page.display()
            );
            documented.push(page_of(target).to_string());
        }
    }
    // One page row per panel (the two smart object panels share one page, in different sections).
    assert_eq!(documented.len(), 5, "{documented:?}");
}
