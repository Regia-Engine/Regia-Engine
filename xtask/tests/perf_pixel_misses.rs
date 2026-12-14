// SPDX-License-Identifier: MPL-2.0
//! The TEST Pixel 9 Pro rows that android-pass measures at Mobile High are re-measured on the current phone and
//! recorded in `docs/perf-budgets.md` next to their bars, and no bar moved (ADR-12531). The first start after install
//! is not listed: `po155_perf_misses` covers it.
//!
//! Each listed row must:
//! - keep its bar cell exactly as agreed (AGENTS.md rule 4: a lane never moves a bar);
//! - keep the earlier number on record (an owner row needs both numbers);
//! - carry one `Pixel v0.9:` note in its Baseline cell that names the phone (`TESTPHONE0002L`), the measured revision
//!   as a full `base` SHA and the earlier number (`old <n>`), and holds exactly one verdict:
//!   - `verdict: closed by` a backticked `cargo xtask android-pass` command aimed at a device (`--device`: the
//!     serial, or the adb address the phone answered on, which the note names beside the serial), or
//!   - `verdict: owner row` with `new <n>` (the number measured) or `owed: <reason>` (why no number could be taken).
//!
//! The check reads the document only. It runs no command and judges no number: the numbers are device measurements
//! recorded in `docs/perf-log.md`, not crate-test asserts.

use std::path::Path;

use xtask::budget_matrix;

/// `(row id, bar cell as agreed, the earlier number on record)`.
const PIXEL_ROWS: [(&str, &str, &str); 3] = [
    ("pixel9pro.frame.mobile_high", "p99 ≤ 16.6 ms", "12.73"),
    (
        "pixel9pro.frame.presented",
        "p99 ≤ 1.05 × refresh interval",
        "1.011",
    ),
    ("pixel9pro.memory", "≤ 700 MB PSS", "659.44"),
];

/// The marker that opens the v0.9 re-measure note in a Baseline cell.
const MARKER: &str = "Pixel v0.9:";

/// adb serial of the TEST Pixel 9 Pro the note must name.
const SERIAL: &str = "TESTPHONE0002L";

/// The closing command a closed row must quote.
const PASS_COMMAND: &str = "cargo xtask android-pass ";

/// The note's text from the marker to the end of the cell, or why it is malformed.
fn note(baseline: &str) -> Result<&str, String> {
    match baseline.matches(MARKER).count() {
        0 => Err(format!("no `{MARKER}` note")),
        1 => Ok(baseline.find(MARKER).map_or("", |at| &baseline[at..])),
        n => Err(format!("{n} `{MARKER}` notes (one per row)")),
    }
}

/// The word after the first `key` that starts a word (so `old ` does not match inside `hold `), up to the next space,
/// `,`, `;` or `)`.
fn word_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let (at, _) = text
        .match_indices(key)
        .find(|(at, _)| !text[..*at].ends_with(|c: char| c.is_alphanumeric()))?;
    let rest = &text[at + key.len()..];
    let end = rest.find([' ', ',', ';', ')']).unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Whether `text` names a measured revision as ``base `<40 lowercase hex digits>` ``.
fn names_full_base(text: &str) -> bool {
    text.match_indices("base `").any(|(at, key)| {
        let rest = &text.as_bytes()[at + key.len()..];
        rest.len() > 40
            && rest[40] == b'`'
            && rest[..40]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    })
}

/// The first backticked span after `key`, if any.
fn backticked_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let at = text.find(key)? + key.len();
    let rest = &text[at..];
    let open = rest.find('`')? + 1;
    let len = rest[open..].find('`')?;
    Some(&rest[open..open + len])
}

/// Problems with one note's verdict; empty when it is well formed.
fn verdict_problems(id: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let verdicts = text.matches("verdict:").count();
    if verdicts != 1 {
        out.push(format!("{id}: the note holds {verdicts} verdicts (exactly one)"));
        return out;
    }
    let closed = text.contains("verdict: closed by ");
    let owner = text.contains("verdict: owner row");
    if !closed && !owner {
        out.push(format!(
            "{id}: the verdict is neither `verdict: closed by` nor `verdict: owner row`"
        ));
    }
    if closed {
        match backticked_after(text, "verdict: closed by ") {
            Some(cmd) if cmd.starts_with(PASS_COMMAND) => {
                if !cmd.contains("--device ") {
                    out.push(format!("{id}: the closing command does not aim at a `--device`"));
                }
            }
            _ => out.push(format!(
                "{id}: a closed row quotes the `{}` command that closed it",
                PASS_COMMAND.trim_end()
            )),
        }
    }
    if owner && word_after(text, "new ").is_none() && !text.contains("owed: ") {
        out.push(format!(
            "{id}: an owner row carries the new number (`new <n>`) or why none was taken (`owed: <reason>`)"
        ));
    }
    out
}

/// Problems with one row; empty when the row meets the acceptance.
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
            "{id}: the earlier number {old} is gone from the Baseline cell"
        ));
    }
    let text = match note(&row.baseline) {
        Ok(text) => text,
        Err(e) => {
            out.push(format!("{id}: {e}"));
            return out;
        }
    };
    if !text.contains(SERIAL) {
        out.push(format!("{id}: the note does not name the phone {SERIAL}"));
    }
    if !names_full_base(text) {
        out.push(format!(
            "{id}: the note does not name the measured revision as base `<full SHA>`"
        ));
    }
    if word_after(text, "old ").is_none_or(str::is_empty) {
        out.push(format!("{id}: the note carries no `old <n>`"));
    }
    out.extend(verdict_problems(id, text));
    out
}

#[test]
fn pixel_rows_carry_a_v09_remeasure_beside_an_unmoved_bar() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let path = root.join(budget_matrix::MATRIX_PATH);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => panic!("{}: {e}", path.display()),
    };
    let matrix = budget_matrix::parse(&text);
    let problems: Vec<String> = PIXEL_ROWS
        .iter()
        .flat_map(|(id, bar, old)| row_problems(id, bar, old, matrix.rows.iter().find(|r| r.id == *id)))
        .collect();
    assert!(problems.is_empty(), "Pixel rows:\n{}", problems.join("\n"));
}

#[test]
fn the_pixel_note_rules_fire() {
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
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let check = |baseline: &str| row_problems("x.frame", "≤ 3", "1.5", Some(&row("≤ 3", baseline)));
    let first = |baseline: &str| check(baseline).into_iter().next().unwrap_or_default();

    let ok_closed = format!(
        "1.5: rc5. Pixel v0.9: phone TESTPHONE0002L, base `{sha}`: 1.2; old 1.5; verdict: closed by \
         `cargo xtask android-pass --device TESTPHONE0002L --cycles 0`"
    );
    assert_eq!(check(&ok_closed), Vec::<String>::new());
    let ok_owner =
        format!("1.5. Pixel v0.9: TESTPHONE0002L, base `{sha}`; old 1.5, new 3.4; verdict: owner row");
    assert_eq!(check(&ok_owner), Vec::<String>::new());
    let ok_owed = format!(
        "1.5. Pixel v0.9: TESTPHONE0002L, base `{sha}`; old 1.5; owed: phone offline; verdict: owner row"
    );
    assert_eq!(check(&ok_owed), Vec::<String>::new());

    let moved = row_problems("x.frame", "≤ 3", "1.5", Some(&row("≤ 4", &ok_closed)));
    assert!(moved[0].contains("bar moved"), "{moved:?}");
    assert!(first("1.5: rc5").contains("no `Pixel v0.9:` note"));
    let gone = row_problems("x.frame", "≤ 3", "9.9", Some(&row("≤ 3", &ok_closed)));
    assert!(gone[0].contains("9.9 is gone"), "{gone:?}");
    let held = ok_owner.replace("old 1.5", "threshold 1.5");
    assert!(first(&held).contains("no `old <n>`"));
    let twice = format!("{ok_closed}. Pixel v0.9: again");
    assert!(first(&twice).contains("2 `Pixel v0.9:` notes"));
    let other_phone = ok_owner.replace("TESTPHONE0002L", "TESTPHONE0001H");
    assert!(first(&other_phone).contains("does not name the phone"));
    assert!(first(&ok_owner.replace(sha, "0123456789")).contains("base `<full SHA>`"));
    assert!(first(&ok_owner.replace(sha, &sha.to_uppercase())).contains("base `<full SHA>`"));
    assert!(first(&ok_owner.replace("old 1.5", "1.5")).contains("no `old <n>`"));
    assert!(first(&ok_owner.replace("; verdict: owner row", "")).contains("0 verdicts"));
    let two_verdicts = format!("{ok_owner}; verdict: owner row");
    assert!(first(&two_verdicts).contains("2 verdicts"));
    assert!(first(&ok_owner.replace("verdict: owner row", "verdict: fine")).contains("neither"));
    let closed_any_backtick = ok_closed.replace("cargo xtask android-pass", "ls");
    assert!(first(&closed_any_backtick).contains("quotes the `cargo xtask android-pass` command"));
    let closed_no_backtick = ok_closed.replace('`', "'");
    assert!(
        check(&closed_no_backtick)
            .iter()
            .any(|p| p.contains("quotes the"))
    );
    let closed_by_address = ok_closed.replace("--device TESTPHONE0002L", "--device 192.0.2.1:5555");
    assert_eq!(check(&closed_by_address), Vec::<String>::new());
    let closed_no_device = ok_closed.replace("--device TESTPHONE0002L ", "");
    assert!(first(&closed_no_device).contains("does not aim at"));
    assert!(first(&ok_owner.replace(", new 3.4", "")).contains("`new <n>`"));
    assert!(row_problems("x.frame", "≤ 3", "1.5", None)[0].contains("row missing"));
}
