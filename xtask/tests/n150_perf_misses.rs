// SPDX-License-Identifier: MPL-2.0
//! The N150 misses outside the AI tick row (ADR-12484): the rows of `docs/perf-budgets.md` whose recorded
//! numbers miss their bar carry a v0.9 note next to the bar, and no bar moved.
//!
//! The AI tick row (`n150.ai-tick`) is checked by `po155_perf_misses.rs`; this file holds the rest of the N150 misses.
//!
//! Each listed row must:
//! - keep its bar cell exactly as v0.8 agreed it (AGENTS.md rule 4: a lane never moves a bar);
//! - keep the number it missed with (an owner row needs the old number beside the new one);
//! - carry one `N150 v0.9:` note in its Baseline cell that ends in a verdict: `closed` with the command that closed
//!   it (a backticked command in the note), or `owner row` with the old number and either the new number or
//!   `DEFERRED` when the device could not be reached.
//!
//! The check reads the document only. It runs no command and judges no number (no wall-clock assert: the numbers
//! are device measurements recorded in `docs/perf-log.md`).

use std::path::Path;

use xtask::budget_matrix;

/// `(row id, bar cell as agreed, the missing number on record)`.
const N150_ROWS: [(&str, &str, &str); 2] = [
    (
        "n150.frame.mobile_low",
        "p99 ≤ 33.3 ms ★ (same promise; Very Low is the shipped default)",
        "61.1",
    ),
    ("n150.first-frame", "≤ 3 s", "48.4 s"),
];

/// The marker that opens the v0.9 note in a Baseline cell.
const MARKER: &str = "N150 v0.9:";

/// What an owner row says when the N150 could not be reached for the re-measure.
const DEFERRED: &str = "owner-deferred (N150)";

/// The note's text from the marker to the end of the cell, or why it is malformed.
fn note(baseline: &str) -> Result<&str, String> {
    match (baseline.matches(MARKER).count(), baseline.find(MARKER)) {
        (1, Some(at)) => Ok(&baseline[at..]),
        (0, _) => Err(format!("no `{MARKER}` note")),
        (n, _) => Err(format!("{n} `{MARKER}` notes (one per row)")),
    }
}

/// Problems with one row's note; empty when the row meets the acceptance.
fn row_problems(id: &str, bar: &str, old: &str, row: Option<&budget_matrix::Row>) -> Vec<String> {
    let Some(row) = row else {
        return vec![format!("{id}: row missing")];
    };
    let mut out = Vec::new();
    if row.bar != bar {
        out.push(format!("{id}: bar moved: `{}` (agreed `{bar}`)", row.bar));
    }
    if !row.baseline.contains(old) {
        out.push(format!(
            "{id}: the missing number {old} is gone from the Baseline cell"
        ));
    }
    match note(&row.baseline) {
        Err(e) => out.push(format!("{id}: {e}")),
        Ok(text) => {
            let closed = text.contains("verdict: closed");
            let owner = text.contains("verdict: owner row");
            if closed == owner {
                out.push(format!(
                    "{id}: the note must end in exactly one of `verdict: closed` or `verdict: owner row`"
                ));
            }
            if closed && !text.contains('`') {
                out.push(format!("{id}: a closed row names the command that closed it"));
            }
            if owner && !text.contains("old ") {
                out.push(format!("{id}: an owner row carries the old number (`old <n>`)"));
            }
            if owner && !text.contains("new ") && !text.contains(DEFERRED) {
                out.push(format!(
                    "{id}: an owner row carries the new number (`new <n>`) or says `{DEFERRED}`"
                ));
            }
        }
    }
    out
}

#[test]
fn n150_misses_carry_a_v09_note_beside_an_unmoved_bar() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let path = root.join(budget_matrix::MATRIX_PATH);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => panic!("{}: {e}", path.display()),
    };
    let matrix = budget_matrix::parse(&text);
    let problems: Vec<String> = N150_ROWS
        .iter()
        .flat_map(|(id, bar, old)| row_problems(id, bar, old, matrix.rows.iter().find(|r| r.id == *id)))
        .collect();
    assert!(problems.is_empty(), "N150 rows:\n{}", problems.join("\n"));
}

#[test]
fn the_note_rules_fire() {
    let row = |bar: &str, baseline: &str| budget_matrix::Row {
        id: "x.frame".into(),
        device: "x".into(),
        metric: "frame".into(),
        scene: String::new(),
        bar: bar.into(),
        source: String::new(),
        command: String::new(),
        baseline: baseline.into(),
        status: None,
        status_text: String::new(),
        line: 1,
    };
    let problems = |r: Option<&budget_matrix::Row>| row_problems("x.frame", "≤ 3 s", "5.1 s", r);

    let ok_deferred = row(
        "≤ 3 s",
        "5.1 s: rc1. N150 v0.9: not run, owner-deferred (N150); verdict: owner row (old 5.1 s)",
    );
    assert!(problems(Some(&ok_deferred)).is_empty());
    let ok_owner = row(
        "≤ 3 s",
        "5.1 s: rc1. N150 v0.9: 4.0 s; verdict: owner row (old 5.1 s, new 4.0 s)",
    );
    assert!(problems(Some(&ok_owner)).is_empty());
    let ok_closed = row(
        "≤ 3 s",
        "5.1 s: rc1. N150 v0.9: 1.2 s with `cargo xtask windows-pass`; verdict: closed",
    );
    assert!(problems(Some(&ok_closed)).is_empty());

    let moved = row(
        "≤ 6 s",
        "5.1 s. N150 v0.9: 4.0 s; verdict: owner row (old 5.1 s, new 4.0 s)",
    );
    assert!(problems(Some(&moved))[0].contains("bar moved"));
    let none = row("≤ 3 s", "5.1 s: rc1");
    assert!(problems(Some(&none))[0].contains("no `N150 v0.9:` note"));
    let lost_old = row("≤ 3 s", "N150 v0.9: 4.0 s; verdict: owner row (old ?, new 4.0 s)");
    assert!(problems(Some(&lost_old))[0].contains("is gone"));
    let closed_no_cmd = row("≤ 3 s", "5.1 s. N150 v0.9: 1.2 s; verdict: closed");
    assert!(problems(Some(&closed_no_cmd))[0].contains("names the command"));
    let no_verdict = row("≤ 3 s", "5.1 s. N150 v0.9: 1.2 s");
    assert!(problems(Some(&no_verdict))[0].contains("exactly one"));
    let owner_no_old = row("≤ 3 s", "5.1 s. N150 v0.9: 4.0 s; verdict: owner row (new 4.0 s)");
    assert!(problems(Some(&owner_no_old))[0].contains("`old <n>`"));
    let owner_no_new = row(
        "≤ 3 s",
        "5.1 s. N150 v0.9: not run; verdict: owner row (old 5.1 s)",
    );
    assert!(problems(Some(&owner_no_new))[0].contains("`owner-deferred (N150)`"));
    let twice = row("≤ 3 s", "5.1 s. N150 v0.9: a. N150 v0.9: b; verdict: closed `x`");
    assert!(problems(Some(&twice))[0].contains("2 `N150 v0.9:` notes"));
    assert!(problems(None)[0].contains("row missing"));
}
