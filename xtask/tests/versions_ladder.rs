// SPDX-License-Identifier: MPL-2.0
//! The version ladder names every released line (v0.9 readiness audit, section 5 item 1; ADR-11913, ADR-12077).
//!
//! `docs/versions.md` is the ladder of record, but its Version table went three rungs stale: v0.7.0, v0.7.2 and
//! v0.8.0 were tagged and v0.9.0 was planned while the table still ended at "v1.0 alpha". Every release note
//! under `docs/releases/` (a `vX.Y.Z.md` file: written at a tag, or kept as the record of a cancelled candidate
//! such as `v0.7.1.md`) must have a row of the Version table for its minor line `vX.Y`. The v0.1 line predates
//! the table (its first row is v0.2.0) and is not checked, and neither is a weekly's date-named note.

use std::path::{Path, PathBuf};

use xtask::adr_index::{RELEASES, release_version};

/// The first minor line the table covers: rows start at v0.2.0.
const FIRST_LINE: (u32, u32) = (0, 2);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

/// The text from the `## Version table` heading up to the next `## ` heading. Panics when the heading is
/// missing, since a ladder without its table is the failure this file is about.
fn version_table(versions: &str) -> &str {
    versions
        .split("\n## Version table")
        .nth(1)
        .expect("docs/versions.md has a `## Version table` heading")
        .split("\n## ")
        .next()
        .unwrap_or_default()
}

/// The first cell of a markdown table row, or `None` when the line is not a table row.
fn first_cell(row: &str) -> Option<&str> {
    let row = row.trim();
    let cell = row.strip_prefix('|')?.split('|').next()?;
    Some(cell.trim())
}

/// Whether a row's first cell is for the minor line `major.minor`: the cell starts with `v<major>.<minor>`
/// and the minor number ends there (so `v0.2.x`, `v0.2.3` and `v0.7.0 (shipped ...)` are rows of `0.2`, `0.2`
/// and `0.7`, while `v0.20` is not a row of `0.2`).
fn row_is_for_line(cell: &str, line: (u32, u32)) -> bool {
    let cell = cell.trim();
    let Some(rest) = cell.strip_prefix(&format!("v{}.", line.0)) else {
        return false;
    };
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    minor.parse::<u32>() == Ok(line.1)
}

/// The released lines that have a note but no row in `table`, as `vX.Y, released in vX.Y.Z` lines in version
/// order. A line below [`FIRST_LINE`] is skipped, and a line is reported once, for its lowest release.
fn missing_lines(table: &str, notes: &[Vec<u32>]) -> Vec<String> {
    let rows: Vec<&str> = table.lines().filter(|line| line.starts_with('|')).collect();
    let mut notes: Vec<&Vec<u32>> = notes.iter().filter(|v| v.len() >= 2).collect();
    notes.sort();
    let mut seen: Vec<(u32, u32)> = Vec::new();
    let mut missing = Vec::new();
    for version in notes {
        let line = (version[0], version[1]);
        if line < FIRST_LINE || seen.contains(&line) {
            continue;
        }
        seen.push(line);
        let has_row = rows
            .iter()
            .filter_map(|row| first_cell(row))
            .any(|cell| row_is_for_line(cell, line));
        if !has_row {
            missing.push(format!(
                "v{}.{}, released in v{}",
                line.0,
                line.1,
                version.iter().map(u32::to_string).collect::<Vec<_>>().join(".")
            ));
        }
    }
    missing
}

/// The notes among `names` that are named for a version, with that version. A weekly's note is named for its date
/// (`2026.12.24.md`, ADR-16714); a weekly has no version line, so it needs no row.
fn version_notes(names: &[String]) -> Vec<(String, Vec<u32>)> {
    let mut notes: Vec<(String, Vec<u32>)> = names
        .iter()
        .filter(|name| name.starts_with('v'))
        .filter_map(|name| Some((name.clone(), release_version(name)?.0)))
        .collect();
    notes.sort();
    notes
}

/// Every release note has a row on the ladder. This is the test form of the audit's item 1: before ADR-11913
/// the table had no row for v0.7 (v0.7.0, v0.7.1, v0.7.2) or v0.8 (v0.8.0).
#[test]
fn every_release_note_has_a_row_on_the_version_ladder() {
    let root = repo_root();
    let versions = std::fs::read_to_string(root.join("docs/versions.md")).expect("docs/versions.md");
    let names: Vec<String> = std::fs::read_dir(root.join(RELEASES))
        .expect("docs/releases")
        .map(|entry| entry.expect("an entry of docs/releases").file_name())
        .filter_map(|name| name.into_string().ok())
        .collect();
    let notes = version_notes(&names);
    assert!(
        !notes.is_empty(),
        "no release note under {RELEASES}; the check read the wrong directory"
    );
    let versions_only: Vec<Vec<u32>> = notes.iter().map(|(_, v)| v.clone()).collect();
    let missing = missing_lines(version_table(&versions), &versions_only);
    assert!(
        missing.is_empty(),
        "docs/versions.md's Version table has no row for these released lines: {}. Add a row per line, \
         naming its release notes (ADR-11913, ADR-12077). Notes read: {:?}",
        missing.join("; "),
        notes.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>()
    );
}

/// The note of a weekly does not ask for a row: the ladder lists version lines.
#[test]
fn a_date_named_weekly_note_needs_no_row() {
    let names = ["2026.12.24.md", "v0.9.1.md", "v0.9.1-lane.md", "README.md"].map(str::to_owned);
    assert_eq!(version_notes(&names), [("v0.9.1.md".to_owned(), vec![0, 9, 1])]);
}

const PRE_FIX_TABLE: &str = "\
## Version table

| Version | Scope |
|---|---|
| v0.2.0 | Baked light. |
| v0.2.x | Baked-light extras. |
| v0.6.0 \"editor complete\" | The editor complete. |
| v1.0 alpha (target about 2027-01-24; ADR-8588) | No new features. |
| v1.0 | A viable product. |

## Not yet placed
";

/// The table without its later rows (no v0.7, v0.8 or v0.9 row) fails for exactly v0.5, v0.7 and
/// v0.8, the lines that shipped in between; v0.2 is covered by its `v0.2.0` and `v0.2.x` rows, the v0.1 line
/// predates the table, and `v1.0 alpha` is the row of line 1.0 and not of any release note.
#[test]
fn the_table_before_the_fix_misses_v0_5_v0_7_and_v0_8() {
    let notes: Vec<Vec<u32>> = vec![
        vec![0, 1, 28],
        vec![0, 2, 0],
        vec![0, 2, 10],
        vec![0, 5, 0],
        vec![0, 6, 0],
        vec![0, 7, 0],
        vec![0, 7, 1],
        vec![0, 7, 2],
        vec![0, 8, 0],
    ];
    assert_eq!(
        missing_lines(PRE_FIX_TABLE, &notes),
        [
            "v0.5, released in v0.5.0",
            "v0.7, released in v0.7.0",
            "v0.8, released in v0.8.0"
        ]
    );
}

/// The rows the fix added satisfy the check once the v0.5.0 row is back too, and a cancelled candidate's note
/// (`v0.7.1`) is covered by its line's row.
#[test]
fn the_fixed_table_passes() {
    let table = PRE_FIX_TABLE.replace(
        "| v1.0 alpha",
        "| v0.5.0 \"multiplayer and tools\" | Multiplayer and tools. |\n\
         | v0.7.0 (shipped 2026-11-23; v0.7.2 2026-11-25) | Game release. |\n\
         | v0.8.0 (tagged 2026-11-30) | Format batch 3. |\n\
         | v0.8.1 | Patch release. |\n\
         | v0.9.0 (freeze 2027-01-10) | Hardening. |\n\
         | v1.0 alpha",
    );
    let notes: Vec<Vec<u32>> = vec![
        vec![0, 2, 0],
        vec![0, 5, 0],
        vec![0, 7, 0],
        vec![0, 7, 1],
        vec![0, 7, 2],
        vec![0, 8, 0],
    ];
    assert_eq!(missing_lines(&table, &notes), Vec::<String>::new());
}

/// A row of line `vX.Y` matches `vX.Y`, `vX.Y.z` and `vX.Y.<anything>`, and not `vX.YY`, another line, or a
/// cell that merely mentions the version later in the row.
#[test]
fn a_row_matches_its_minor_line_only() {
    assert!(row_is_for_line("v0.2.0", (0, 2)));
    assert!(row_is_for_line("v0.2.x", (0, 2)));
    assert!(row_is_for_line(
        " v0.7.0 (shipped 2026-11-23; v0.7.2 2026-11-25) ",
        (0, 7)
    ));
    assert!(row_is_for_line("v1.0 alpha (after v0.9.0)", (1, 0)));
    assert!(!row_is_for_line("v0.20", (0, 2)));
    assert!(!row_is_for_line("v0.7.0", (0, 8)));
    assert!(!row_is_for_line("v1.0 | v0.8.0 is done", (0, 8)));
    assert!(!row_is_for_line("Version", (0, 2)));
    assert!(!row_is_for_line("---", (0, 2)));
    assert_eq!(
        first_cell("| v0.8.0 (tagged) | Format batch 3. |"),
        Some("v0.8.0 (tagged)")
    );
    assert_eq!(first_cell("not a row"), None);
}

/// The Version table ends at the next level-2 heading, so versions named in later sections (`## Not yet
/// placed`, the v1.0 checklist, the historical burn-down note) do not count as rows.
#[test]
fn the_table_ends_at_the_next_heading() {
    let versions = "# Versions\n\nintro\n\n## Version table\n\n| Version | Scope |\n|---|---|\n| v0.2.0 | x |\n\n## Not yet placed\n\n| v0.9.0 | named here only |\n";
    assert_eq!(
        version_table(versions),
        "\n\n| Version | Scope |\n|---|---|\n| v0.2.0 | x |\n"
    );
    assert_eq!(
        missing_lines(version_table(versions), &[vec![0, 9, 0]]),
        ["v0.9, released in v0.9.0"]
    );
}

/// A rung of the v1.0-alpha burn-down that the Version table must keep: a row whose first cell starts with
/// `cell_prefix`, and the text that row must carry (matched case-insensitively anywhere in the row).
struct Rung {
    /// How a failure names the rung.
    label: &'static str,
    /// The start of the row's first cell.
    cell_prefix: &'static str,
    /// Text the row must contain.
    must_contain: &'static [&'static str],
}

/// The burn-down rungs and the parked list (ADR-10517, ADR-10625 point 3), in ladder order; the v0.8.0 rung requires
/// both the tag and the plan target, so the row and the plan's tag list agree (ADR-12407).
const BURNDOWN_RUNGS: [Rung; 4] = [
    Rung {
        label: "v0.8 (v0.8.0, tagged 2026-11-30; plan target 2026-12-30)",
        cell_prefix: "v0.8.0",
        must_contain: &["2026-11-30", "a32a92fc44", "2026-12-30"],
    },
    Rung {
        label: "v0.9 (v0.9.0, freeze Sun 2027-01-10, tag Sun 2027-01-17)",
        cell_prefix: "v0.9.0",
        must_contain: &["2027-01-10", "2027-01-17"],
    },
    Rung {
        label: "v1.0 alpha (tag v1.0.0-alpha.1, Sun 2027-01-24)",
        cell_prefix: "v1.0 alpha",
        must_contain: &["`v1.0.0-alpha.1`", "2027-01-24"],
    },
    Rung {
        label: "Parked",
        cell_prefix: "Parked",
        must_contain: &[
            "consoles",
            "general web game",
            "google play services",
            "digital humans",
            "visual-graph codegen",
            "wasm mod sdk",
            "destruction level 3",
            "vr hardware tests",
            "app store/testflight",
        ],
    },
];

/// What the table lacks of [`BURNDOWN_RUNGS`]: a missing row, a row without one of its required texts, or rows out
/// of ladder order. Empty when every rung is present, complete and in order.
fn burndown_rung_problems(table: &str) -> Vec<String> {
    let rows: Vec<&str> = table.lines().filter(|line| line.starts_with('|')).collect();
    let mut problems = Vec::new();
    let mut last_index: Option<usize> = None;
    for rung in &BURNDOWN_RUNGS {
        let found = rows
            .iter()
            .enumerate()
            .find(|(_, row)| first_cell(row).is_some_and(|cell| cell.starts_with(rung.cell_prefix)));
        let Some((index, row)) = found else {
            problems.push(format!("no row for {}", rung.label));
            continue;
        };
        let row_lower = row.to_lowercase();
        let absent: Vec<&str> = rung
            .must_contain
            .iter()
            .copied()
            .filter(|text| !row_lower.contains(&text.to_lowercase()))
            .collect();
        if !absent.is_empty() {
            problems.push(format!("the {} row lacks {}", rung.label, absent.join(", ")));
        }
        if last_index.is_some_and(|last| index < last) {
            problems.push(format!("the {} row is above the rung before it", rung.label));
        }
        last_index = Some(index);
    }
    problems
}

/// The ladder carries the v0.8, v0.9 and v1.0 alpha rungs and keeps the Parked row with every parked item
/// (ADR-12407).
#[test]
fn versions_ladder_lists_v08_v09_alpha() {
    let versions = std::fs::read_to_string(repo_root().join("docs/versions.md")).expect("docs/versions.md");
    let problems = burndown_rung_problems(version_table(&versions));
    assert!(
        problems.is_empty(),
        "docs/versions.md's Version table does not match the burn-down tags (ADR-10517, ADR-10625, ADR-12407): {}",
        problems.join("; ")
    );
}

/// The table as it stood on the `v0.7.0` tag (shortened scopes, same first cells and Parked list) fails for the
/// missing v0.8 and v0.9 rows, the alpha row's missing tag name, and the parked items added since.
#[test]
fn the_v0_7_0_table_fails_the_burndown_rungs() {
    let table = "\
| Version | Scope |
|---|---|
| v0.6.0 \"editor complete\" (owner plan 2026-11-12, ADR-8588) | The editor complete. |
| v1.0 alpha (target about 2027-01-24; owner plan 2026-11-12, ADR-8588) | No new features. |
| v1.0 | A viable product. |
| v1.2 | Destruction and fracture level 3. |
| macOS/iOS release | Owner-gated. |
| Parked | (not part of \"complete\") Consoles, web, digital humans, visual-graph codegen, Google Play services, mod SDK (WASM): parked, owner to place. |
";
    assert_eq!(
        burndown_rung_problems(table),
        [
            "no row for v0.8 (v0.8.0, tagged 2026-11-30; plan target 2026-12-30)",
            "no row for v0.9 (v0.9.0, freeze Sun 2027-01-10, tag Sun 2027-01-17)",
            "the v1.0 alpha (tag v1.0.0-alpha.1, Sun 2027-01-24) row lacks `v1.0.0-alpha.1`",
            "the Parked row lacks general web game, wasm mod sdk, destruction level 3, vr hardware tests, \
             app store/testflight",
        ]
    );
}

/// A rung found below the one before it is reported, and a `v0.8.1` or `v1.0` row does not stand in for the
/// `v0.8.0` or `v1.0 alpha` rung.
#[test]
fn burndown_rungs_need_their_own_rows_in_order() {
    let table = "\
| Version | Scope |
|---|---|
| v0.8.1 | Patch release, 2026-11-30 a32a92fc44 2026-12-30. |
| v1.0 alpha (tag `v1.0.0-alpha.1` Sun 2027-01-24) | No new features. |
| v0.9.0 (freeze 2027-01-10; tag 2027-01-17) | Hardening. |
| v1.0 | `v1.0.0-alpha.1` 2027-01-24 |
| Parked | Consoles, a general web game, Google Play services, digital humans, visual-graph codegen, the WASM mod SDK, destruction level 3 (v1.2), VR hardware tests, and App Store/TestFlight submission. |
";
    assert_eq!(
        burndown_rung_problems(table),
        [
            "no row for v0.8 (v0.8.0, tagged 2026-11-30; plan target 2026-12-30)",
            "the v1.0 alpha (tag v1.0.0-alpha.1, Sun 2027-01-24) row is above the rung before it",
        ]
    );
}
