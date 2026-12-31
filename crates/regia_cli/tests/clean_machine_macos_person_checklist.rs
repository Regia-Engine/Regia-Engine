// SPDX-License-Identifier: MPL-2.0
//! `book/start/clean-machine-macos-person.md` (ADR-12529): the checklist a person follows to install the
//! engine on a clean Mac from the book, create a project and package it in the editor as an unsigned
//! `.app`. It must match the agent script's steps (`scripts/clean-machine-macos-agent.sh`, ADR-12491) so
//! the two runs compare row by row. These tests read the agent script's `--dry-run` plan and pin that the
//! checklist has one row per plan step in the plan's order, that every book row names the page and
//! section the script reads, that the record form lists the same rows, and that the page copies none of
//! the plan's commands.

use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;

/// The checklist's marker for a row with no agent step.
#[cfg(unix)]
const PERSON_ONLY: &str = "person only";

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn page_path() -> PathBuf {
    repo().join("book/start/clean-machine-macos-person.md")
}

fn page() -> String {
    std::fs::read_to_string(page_path())
        .unwrap_or_else(|e| panic!("read the person checklist {}: {e}", page_path().display()))
}

/// The agent script's dry-run plan, reading the repository's book. The dry run prints the plan on any
/// Unix host and creates nothing, so the home folder it names need not exist.
#[cfg(unix)]
fn plan() -> String {
    let out = Command::new("sh")
        .arg(repo().join("scripts/clean-machine-macos-agent.sh"))
        .args([
            "--dry-run",
            "--home",
            "/nonexistent/clean-home",
            "--archive",
            "/nonexistent/regia-engine-0.9.0.tar.gz",
        ])
        .output()
        .expect("sh runs the agent script");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "agent dry run failed: {text}");
    text
}

/// One step of the agent plan: the key the checklist uses, and the plan line it came from.
#[cfg(unix)]
struct PlanStep {
    key: String,
    line: String,
}

/// The plan's steps in order. `== step N: …` becomes `step N`, `== step: NAME (…)` becomes `NAME`, and
/// `== harness: WHAT (…)` becomes `harness: WHAT`. The `== plan` and `== report` lines are not steps.
#[cfg(unix)]
fn plan_steps(plan: &str) -> Vec<PlanStep> {
    let cut = |s: &str| s.split(" (").next().unwrap_or(s).trim().to_string();
    plan.lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("== ")?;
            let key = if let Some(named) = rest.strip_prefix("step: ") {
                cut(named)
            } else if let Some(numbered) = rest.strip_prefix("step ") {
                format!("step {}", numbered.split(':').next()?.trim())
            } else {
                let harness = rest.strip_prefix("harness: ")?;
                format!("harness: {}", cut(harness))
            };
            Some(PlanStep {
                key,
                line: line.to_string(),
            })
        })
        .collect()
}

/// The rows of the first table under `heading` whose header starts with `| # | Agent step |`, as
/// (agent-step key, whole row).
fn table_rows(page: &str, heading: &str) -> Vec<(String, String)> {
    let section = page
        .split_once(heading)
        .unwrap_or_else(|| panic!("the page has no `{heading}` section"))
        .1;
    let mut rows = Vec::new();
    let mut in_table = false;
    for line in section.lines() {
        if line.starts_with("## ") {
            break;
        }
        if line.starts_with("| # | Agent step |") {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        if !line.starts_with('|') {
            if rows.is_empty() {
                continue;
            }
            break;
        }
        if line.starts_with("|---") {
            continue;
        }
        let cell = line.split('|').nth(2).unwrap_or("").trim();
        let key = cell.trim_matches('`').to_string();
        rows.push((key, line.to_string()));
    }
    assert!(
        !rows.is_empty(),
        "no `| # | Agent step |` table under `{heading}`"
    );
    rows
}

#[cfg(unix)]
fn checklist_rows() -> Vec<(String, String)> {
    table_rows(&page(), "## The checklist")
}

/// Requires a POSIX `sh` to run `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn the_checklist_has_one_row_per_agent_step_in_the_plans_order() {
    let plan = plan();
    let steps: Vec<String> = plan_steps(&plan).into_iter().map(|s| s.key).collect();
    assert!(
        steps.len() >= 12,
        "the agent plan has fewer steps than expected (the parser broke?): {steps:?}\n{plan}"
    );
    let rows: Vec<String> = checklist_rows()
        .into_iter()
        .map(|(key, _)| key)
        .filter(|key| key != PERSON_ONLY)
        .collect();
    assert_eq!(
        rows, steps,
        "the person checklist's Agent step column must list the agent plan's steps, in order"
    );
}

/// Requires a POSIX `sh` to run `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn every_book_row_names_the_page_and_section_the_script_reads() {
    let plan = plan();
    let rows = checklist_rows();
    let mut book_steps = 0;
    for step in plan_steps(&plan) {
        // `== step N: book install.md § 0 (unpack)`: the source is between `book ` and ` (`.
        let Some(source) = step
            .line
            .split_once(": book ")
            .map(|(_, s)| s.split(" (").next().unwrap_or(s).trim().to_string())
        else {
            continue;
        };
        book_steps += 1;
        let (_, row) = rows
            .iter()
            .find(|(key, _)| *key == step.key)
            .unwrap_or_else(|| panic!("no checklist row for `{}`", step.key));
        assert!(
            row.contains(&source),
            "the checklist row for `{}` does not name `{source}`, which the script reads:\n{row}",
            step.key
        );
        let file = source.split(" §").next().unwrap_or(&source);
        assert!(
            row.contains(&format!("]({file})")) || row.contains(&format!("](../{file})")),
            "the checklist row for `{}` does not link `{file}`:\n{row}",
            step.key
        );
    }
    assert!(
        book_steps >= 7,
        "the agent plan names fewer book steps than expected: {book_steps}\n{plan}"
    );
}

#[test]
fn the_record_form_lists_the_checklist_rows() {
    let page = page();
    let checklist: Vec<String> = table_rows(&page, "## The checklist")
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    let record: Vec<String> = table_rows(&page, "## Record form")
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(
        record, checklist,
        "the record form must have one row per checklist row, in the same order"
    );
}

/// Requires a POSIX `sh` to run `scripts/clean-machine-macos-agent.sh --dry-run`.
#[cfg(unix)]
#[test]
fn the_page_copies_none_of_the_plans_commands() {
    let plan = plan();
    let page = page();
    let commands: Vec<&str> = plan
        .lines()
        .filter_map(|line| line.strip_prefix("$ "))
        .map(str::trim)
        .collect();
    assert!(
        commands.len() >= 10,
        "the agent plan has fewer commands than expected: {commands:?}"
    );
    for command in commands {
        assert!(
            !page.contains(command),
            "the person checklist copies `{command}`; point at the book page instead"
        );
    }
}

#[test]
fn the_page_is_in_the_summary_and_its_links_resolve() {
    let summary = std::fs::read_to_string(repo().join("book/SUMMARY.md")).expect("read SUMMARY.md");
    assert!(
        summary.contains("](start/clean-machine-macos-person.md)"),
        "book/SUMMARY.md does not list start/clean-machine-macos-person.md"
    );
    let page = page();
    let dir = page_path().parent().expect("the page has a folder").to_path_buf();
    let mut links = 0;
    for piece in page.split("](").skip(1) {
        let target = piece.split(')').next().unwrap_or("");
        let file = target.split('#').next().unwrap_or("");
        if file.is_empty() || file.contains("://") {
            continue;
        }
        links += 1;
        assert!(
            dir.join(file).is_file(),
            "the person checklist links `{target}`, which does not exist"
        );
    }
    assert!(
        links >= 8,
        "the page links fewer book pages than expected: {links}"
    );
}
