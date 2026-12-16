// SPDX-License-Identifier: MPL-2.0
//! Checks the Steam Deck re-measurement notes in `docs/perf-budgets.md` (ADR-12485).
//! First-frame, teleport-fill and memory rows preserve their agreed bars and previous measurements.
//!
//! Each listed row must:
//! - keep its bar cell exactly as agreed;
//! - keep the v0.8 number it missed with (an owner row needs both numbers);
//! - carry one `Deck v0.9:` note in its Baseline cell that ends in a verdict: `closed` with the command that closed
//!   it (a backticked command in the note), or `owner row` with the old number and the new one.
//!
//! The check reads the document only. It runs no command and judges no number (no wall-clock assert: the numbers
//! are product measurements recorded in `docs/perf-log.md`).

use std::path::Path;

use xtask::budget_matrix;

/// `(row id, bar cell as agreed, the v0.8 number on record)`.
const DECK_ROWS: [(&str, &str, &str); 3] = [
    (
        "deck.first-frame",
        "≤ 3 s warm (`06` § 4); ≤ 12 s cold ★",
        "16.5 s cold",
    ),
    (
        "deck.load.teleport_fill",
        "≤ 2.0 s ★, 0 frames > 33 ms ★",
        "1.541-1.558 s",
    ),
    (
        "deck.memory",
        "≤ 1.5 GB RSS (`06` § 4); VRAM ≤ 6.0 GB ★ shared",
        "RSS 319-336 MB",
    ),
];

/// The marker that opens the v0.9 re-measure note in a Baseline cell.
const MARKER: &str = "Deck v0.9:";

/// The note's text from the marker to the end of the cell, or why it is malformed.
fn note(baseline: &str) -> Result<&str, String> {
    match baseline.matches(MARKER).count() {
        0 => Err(format!("no `{MARKER}` note")),
        1 => Ok(&baseline[baseline.find(MARKER).unwrap_or(0)..]),
        n => Err(format!("{n} `{MARKER}` notes (one per row)")),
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
            "{id}: the v0.8 number {old} is gone from the Baseline cell"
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
        }
    }
    out
}

#[test]
fn deck_rows_carry_a_v09_remeasure_beside_an_unmoved_bar() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let path = root.join(budget_matrix::MATRIX_PATH);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => panic!("{}: {e}", path.display()),
    };
    let matrix = budget_matrix::parse(&text);
    let problems: Vec<String> = DECK_ROWS
        .iter()
        .flat_map(|(id, bar, old)| row_problems(id, bar, old, matrix.rows.iter().find(|r| r.id == *id)))
        .collect();
    assert!(problems.is_empty(), "Deck rows:\n{}", problems.join("\n"));
}

#[test]
fn deck_memory_verdict_keeps_the_cold_peak_miss_visible() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/perf-budgets.md");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let matrix = budget_matrix::parse(&text);
    let row = matrix
        .rows
        .iter()
        .find(|row| row.id == "deck.memory")
        .unwrap_or_else(|| panic!("deck.memory: row missing"));
    let text = note(&row.baseline).unwrap_or_else(|e| panic!("deck.memory: {e}"));
    assert!(
        text.contains("1.93-2.12 GB"),
        "the recorded cold peak must remain visible"
    );
    assert!(
        text.contains("verdict: owner row"),
        "the matrix defines memory as peak RSS; settled RSS cannot close the cold peak miss"
    );
    assert!(
        !text.contains("verdict: closed"),
        "the cold peak exceeds the unchanged 1.5 GB bar"
    );
}

#[test]
fn the_deck_note_rules_fire() {
    let row = |bar: &str, baseline: &str| budget_matrix::Row {
        id: "deck.x".into(),
        device: "deck".into(),
        metric: "x".into(),
        scene: String::new(),
        bar: bar.into(),
        source: String::new(),
        command: String::new(),
        baseline: baseline.into(),
        status: None,
        status_text: String::new(),
        line: 1,
    };
    let bar = "≤ 12 s cold";
    let ok_owner = row(
        bar,
        "16.5 s: v047. Deck v0.9: 13 s; verdict: owner row (old 16.5 s, new 13 s)",
    );
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&ok_owner)).is_empty());
    let ok_closed = row(
        bar,
        "16.5 s: v047. Deck v0.9: 8.9 s with `deck-pass.sh hello`; verdict: closed",
    );
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&ok_closed)).is_empty());

    let moved = row(
        "≤ 20 s cold",
        "16.5 s. Deck v0.9: 13 s; verdict: owner row (old 16.5 s)",
    );
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&moved))[0].contains("bar moved"));
    let none = row(bar, "16.5 s: v047");
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&none))[0].contains("no `Deck v0.9:` note"));
    let lost_old = row(bar, "Deck v0.9: 13 s; verdict: owner row (old ?)");
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&lost_old))[0].contains("is gone"));
    let closed_no_cmd = row(bar, "16.5 s. Deck v0.9: 8.9 s; verdict: closed");
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&closed_no_cmd))[0].contains("names the command"));
    let no_verdict = row(bar, "16.5 s. Deck v0.9: 8.9 s");
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&no_verdict))[0].contains("exactly one"));
    let twice = row(bar, "16.5 s. Deck v0.9: a. Deck v0.9: b; verdict: closed `x`");
    assert!(row_problems("deck.x", bar, "16.5 s", Some(&twice))[0].contains("2 `Deck v0.9:` notes"));
    assert!(row_problems("deck.x", bar, "16.5 s", None)[0].contains("row missing"));
}
