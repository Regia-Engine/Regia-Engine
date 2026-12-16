// SPDX-License-Identifier: MPL-2.0
//! PO-155 (v0.9, ADR-12190): the perf misses that v08-budget-matrix put on record are re-measured on their hosts and
//! recorded in `docs/perf-budgets.md` next to their bars, and no bar moved.
//!
//! Each listed row must:
//! - keep its bar cell exactly as v0.8 agreed it (AGENTS.md rule 4: a lane never moves a bar);
//! - keep the v0.8 number it missed with (an owner row needs both numbers);
//! - carry one `PO-155 v0.9:` note in its Baseline cell that ends in a verdict: `closed` with the command that closed
//!   it (a backticked command in the note), or `owner row` with the old number and the new one (or the reason the host
//!   could not run it: offline, lead-only).
//!
//! The check reads the document only. It runs no command and judges no number (no wall-clock assert: the numbers
//! are product measurements recorded in `docs/perf-log.md`).

use std::path::Path;

use xtask::budget_matrix;

/// `(row id, bar cell as agreed, the v0.8 number on record)`.
const PO155_ROWS: [(&str, &str, &str); 8] = [
    ("rtx5080.frame.sweep_high", "p99 ≤ 5.5 ms ★", "15.81"),
    ("rtx5080.frame.showcase_high", "p99 ≤ 5.5 ms ★", "32.50"),
    (
        "rx7900.frame.sweep_high",
        "p99 ≤ 7.0 ms (a partner game's bar)",
        "10.27",
    ),
    ("rx7900.frame.showcase_high", "p99 ≤ 7.0 ms", "19.06"),
    ("deck.frame.showcase_40", "p99 ≤ 25 ms ★", "25.2"),
    ("n150.ai-tick", "p99 ≤ 8.3 ms (device line)", "12.62"),
    ("rtx3080ti.first-frame", "≤ 3 s", "5.1 s"),
    ("pixel9pro.first-frame.after_install", "≤ 5 s", "5702"),
];

/// The marker that opens the v0.9 re-measure note in a Baseline cell.
const MARKER: &str = "PO-155 v0.9:";

/// The note's text from the marker to the end of the cell, or why it is malformed.
fn note(baseline: &str) -> Result<&str, String> {
    let count = baseline.matches(MARKER).count();
    match count {
        0 => Err(format!("no `{MARKER}` note")),
        1 => Ok(&baseline[baseline.find(MARKER).unwrap_or(0)..]),
        n => Err(format!("{n} `{MARKER}` notes (one per row)")),
    }
}

/// Returns true if `text` contains a backticked command (at least two whitespace-separated tokens,
/// so a bare commit SHA like `` `4501beb2e0` `` does not qualify).
fn has_backticked_command(text: &str) -> bool {
    let mut parts = text.split('`');
    let _ = parts.next();
    while let Some(code) = parts.next() {
        let Some(_) = parts.next() else {
            break;
        };
        if code.split_whitespace().count() >= 2 {
            return true;
        }
    }
    false
}

/// Returns true if `text` contains a measurement value (a digit followed by a unit like ms, s, fps).
fn has_measurement(text: &str) -> bool {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    tokens.windows(2).any(|w| {
        let num = w[0].trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':'));
        let unit = w[1].trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':' | '.'));
        num.chars().any(|c| c.is_ascii_digit())
            && matches!(
                unit,
                "ms" | "s" | "us" | "µs" | "ns" | "fps" | "MB" | "MiB" | "KB"
            )
    })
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
            "{id}: the v0.8 number {old} is gone from the Baseline cell"
        ));
    }
    match note(&row.baseline) {
        Err(e) => out.push(format!("{id}: {e}")),
        Ok(text) => {
            let verdict_count = text.matches("verdict:").count();
            let closed_count = text.matches("verdict: closed").count();
            let owner_count = text.matches("verdict: owner row").count();
            if verdict_count != 1 || closed_count + owner_count != 1 {
                out.push(format!(
                    "{id}: the note must end in exactly one of `verdict: closed` or `verdict: owner row`"
                ));
            }
            if closed_count == 1 {
                if !has_backticked_command(text) {
                    out.push(format!("{id}: a closed row names the command that closed it"));
                }
                if !has_measurement(text) {
                    out.push(format!("{id}: a closed row records a new measurement"));
                }
            }
            if owner_count == 1 {
                let tail = text.split("verdict: owner row").nth(1).unwrap_or("");
                if !tail.contains("old ") {
                    out.push(format!("{id}: an owner row carries the old number (`old <n>`)"));
                }
                let has_new_number = tail.contains("new ") && tail.chars().any(|c| c.is_ascii_digit());
                let has_owed_reason = tail.contains("new: owed");
                if !has_new_number && !has_owed_reason {
                    out.push(format!(
                        "{id}: an owner row carries a new number (`new <n>`) or an explicit owed reason (`new: owed ...`)"
                    ));
                }
            }
        }
    }
    out
}

#[test]
fn po155_rows_carry_a_v09_remeasure_beside_an_unmoved_bar() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let path = root.join(budget_matrix::MATRIX_PATH);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => panic!("{}: {e}", path.display()),
    };
    let matrix = budget_matrix::parse(&text);
    let problems: Vec<String> = PO155_ROWS
        .iter()
        .flat_map(|(id, bar, old)| row_problems(id, bar, old, matrix.rows.iter().find(|r| r.id == *id)))
        .collect();
    assert!(problems.is_empty(), "PO-155 rows:\n{}", problems.join("\n"));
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
    let ok_owner = row(
        "≤ 3 s",
        "5.1 s: rc1. PO-155 v0.9: 4.0 s; verdict: owner row (old 5.1 s, new 4.0 s)",
    );
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&ok_owner)).is_empty());
    let ok_closed = row(
        "≤ 3 s",
        "5.1 s: rc1. PO-155 v0.9: 1.2 s with `cargo xtask windows-pass`; verdict: closed",
    );
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&ok_closed)).is_empty());

    let moved = row(
        "≤ 6 s",
        "5.1 s. PO-155 v0.9: 4.0 s; verdict: owner row (old 5.1 s)",
    );
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&moved))[0].contains("bar moved"));
    let none = row("≤ 3 s", "5.1 s: rc1");
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&none))[0].contains("no `PO-155 v0.9:` note"));
    let lost_old = row("≤ 3 s", "PO-155 v0.9: 4.0 s; verdict: owner row (old ?)");
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&lost_old))[0].contains("is gone"));
    let closed_no_cmd = row("≤ 3 s", "5.1 s. PO-155 v0.9: 1.2 s; verdict: closed");
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&closed_no_cmd))[0].contains("names the command"));
    let no_verdict = row("≤ 3 s", "5.1 s. PO-155 v0.9: 1.2 s");
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&no_verdict))[0].contains("exactly one"));
    let twice = row(
        "≤ 3 s",
        "5.1 s. PO-155 v0.9: a. PO-155 v0.9: b; verdict: closed `x`",
    );
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&twice))[0].contains("2 `PO-155 v0.9:` notes"));
    let owner_no_new = row("≤ 3 s", "5.1 s. PO-155 v0.9: verdict: owner row (old 5.1 s)");
    assert!(
        row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&owner_no_new))
            .iter()
            .any(|p| p.contains("new number"))
    );
    let closed_bare_sha = row("≤ 3 s", "5.1 s. PO-155 v0.9: base `4501beb2e0`; verdict: closed");
    let sha_problems = row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&closed_bare_sha));
    assert!(sha_problems.iter().any(|p| p.contains("names the command")));
    assert!(sha_problems.iter().any(|p| p.contains("new measurement")));
    let repeated_verdict = row(
        "≤ 3 s",
        "5.1 s. PO-155 v0.9: 1.2 s with `cargo xtask windows-pass`; verdict: closed; verdict: closed",
    );
    assert!(
        row_problems("x.frame", "≤ 3 s", "5.1 s", Some(&repeated_verdict))
            .iter()
            .any(|p| p.contains("exactly one"))
    );
    assert!(row_problems("x.frame", "≤ 3 s", "5.1 s", None)[0].contains("row missing"));
}
