// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask book-check` reads the feature inventory: every status is `built`, `parked`, or
//! `partial` in a row the alpha table names (ADR-11187). The repository must pass, each rule must
//! fail on the one input that breaks it, and a book without an inventory is not checked.
//!
//! Fixtures live in a fresh `regia_test_utils::TempDir` (process id plus a counter) that removes
//! itself; nothing is written under the source tree.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use regia_test_utils::TempDir;
use xtask::book;
use xtask::feature_inventory::{self, ALPHA_TABLE, EXPORT_MANIFEST, INVENTORY_CSV, Report};

/// The repository root (the workspace that built this test binary).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent")
        .to_path_buf()
}

/// An inventory with the real header: one record per `(name, status)`, each on its own CRLF line.
fn inventory(rows: &[(&str, &str)]) -> String {
    let mut text = String::from("name,area,status,documented,owner,kind,notes\r\n");
    for (name, status) in rows {
        let _ = writeln!(text, "{name},area,{status},NONE,owner,feature,note\r");
    }
    text
}

/// An alpha table with the real columns: one row per `(name, status)`.
fn alpha_table(rows: &[(&str, &str)]) -> String {
    let mut text = String::from(
        "# The alpha table\n\n| Id | Inventory row | Status | What is still missing | Closes with | By |\n\
         |---|---|---|---|---|---|\n",
    );
    for (name, status) in rows {
        let _ = writeln!(text, "| FI-00 | {name} | {status} | a gap | a lane | v0.9.0 |");
    }
    text
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("the path has a parent")).expect("create the directory");
    std::fs::write(path, text).expect("write the fixture");
}

/// The code of every finding, in order.
fn codes(report: &Report) -> Vec<&str> {
    report
        .findings
        .iter()
        .map(|finding| finding.split(':').next().unwrap_or_default())
        .collect()
}

/// Five rows in the shape of the baseline feature inventory: eight ladder rows `deferred`,
/// twenty-four `partial`, the rest `built`.
const BEFORE_THE_PASS: [(&str, &str); 5] = [
    ("Consoles", "deferred"),
    ("iOS release", "deferred"),
    ("regia", "built"),
    ("QUIC transport", "partial"),
    ("Lobbies", "partial"),
];

/// The acceptance: the repository's inventory shows only `built`, `parked`, or a row the alpha
/// table names, and every alpha-table row is one such open inventory row.
#[test]
fn inventory_status_is_built_parked_or_alpha() {
    let root = repo_root();
    let report = feature_inventory::check(&root)
        .unwrap_or_else(|error| panic!("reading the inventory under {}: {error:#}", root.display()));
    eprintln!("{}", report.summary());
    // The full feature inventory holds over five thousand rows; far fewer indicates truncation.
    assert!(
        report.rows >= 5000,
        "the inventory has {} rows; a merge truncated it",
        report.rows
    );
    assert!(
        report.findings.is_empty(),
        "the inventory must show only `built`, `parked` or a row the alpha table names:\n{}",
        report.findings.join("\n")
    );
}

/// The state before this pass: `deferred` was never one of the three statuses, and a `partial`
/// row with no alpha table is open without an owner.
#[test]
fn the_inventory_before_the_pass_fails() {
    let report = feature_inventory::check_inventory(&inventory(&BEFORE_THE_PASS), None);
    assert_eq!(report.rows, BEFORE_THE_PASS.len());
    assert_eq!(
        codes(&report),
        [
            "unknown_status",
            "unknown_status",
            "open_row_not_in_alpha_table",
            "open_row_not_in_alpha_table",
        ]
    );
    assert!(
        report.findings[0].contains("line 2: `Consoles` is `deferred`"),
        "{}",
        report.findings[0]
    );
    assert!(
        report.findings[2].contains("`QUIC transport` is partial and")
            && report.findings[2].contains("is missing"),
        "{}",
        report.findings[2]
    );
}

/// Only the three lower-case spellings are statuses: a retired one, a capitalized one and an
/// empty cell each fail on their own line.
#[test]
fn any_other_spelling_is_not_a_status() {
    let report = feature_inventory::check_inventory(
        &inventory(&[
            ("regia::app", "built"),
            ("A", "Built"),
            ("B", "built "),
            ("C", ""),
        ]),
        None,
    );
    assert_eq!(report.built, 1);
    assert_eq!(
        codes(&report),
        ["unknown_status", "unknown_status", "unknown_status"]
    );
    assert!(report.findings[0].contains("line 3: `A` is `Built`"));
    assert!(report.findings[1].contains("line 4: `B` is `built `"));
    assert!(report.findings[2].contains("line 5: `C` is ``"));
}

/// `built` and `parked` close a row. A `partial` row is open exactly when the alpha table names
/// it once, as `partial`.
#[test]
fn a_partial_row_is_open_only_when_the_alpha_table_names_it() {
    let rows = [
        ("A", "built"),
        ("B", "parked"),
        ("C", "partial"),
        ("D", "partial"),
    ];
    let open = [("C", "partial")];

    let report = feature_inventory::check_inventory(&inventory(&rows), Some(alpha_table(&open).as_str()));
    assert_eq!(codes(&report), ["open_row_not_in_alpha_table"]);
    assert!(
        report.findings[0].contains("line 5: `D` is partial and") && report.findings[0].contains(ALPHA_TABLE),
        "{}",
        report.findings[0]
    );
    assert_eq!(
        (report.built, report.parked, report.open, report.alpha_rows),
        (1, 1, 1, 1)
    );

    let report =
        feature_inventory::check_inventory(&inventory(&rows[..3]), Some(alpha_table(&open).as_str()));
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_eq!(
        report.summary(),
        "3 rows: built 1, parked 1, open 1; the alpha table names 1"
    );

    // An alpha row whose status is not `partial` does not open the row it names.
    let closed = alpha_table(&[("C", "built")]);
    let report = feature_inventory::check_inventory(&inventory(&rows[..3]), Some(closed.as_str()));
    assert_eq!(
        codes(&report),
        ["open_row_not_in_alpha_table", "alpha_row_status_mismatch"]
    );
}

/// Each way an alpha-table row can disagree with the inventory fails with its own code, and the
/// inventory's findings come first.
#[test]
fn an_alpha_row_must_match_one_inventory_row_and_its_status() {
    let inventory = inventory(&[
        ("A", "partial"),
        ("Twin", "partial"),
        ("Twin", "partial"),
        ("Closed", "built"),
    ]);
    let table = alpha_table(&[
        ("A", "parked"),
        ("Nope", "partial"),
        ("Twin", "partial"),
        ("Closed", "built"),
    ]);
    let report = feature_inventory::check_inventory(&inventory, Some(table.as_str()));
    assert_eq!(
        codes(&report),
        [
            "open_row_not_in_alpha_table",
            "alpha_row_status_mismatch",
            "alpha_row_not_in_inventory",
            "alpha_row_ambiguous",
            "alpha_row_closed",
        ]
    );
    assert!(
        report.findings[1].contains("line 5: the table says `parked`, the inventory (line 2) says `partial`"),
        "{}",
        report.findings[1]
    );
    assert!(
        report.findings[2].contains("line 6: `Nope` is not a row of")
            && report.findings[2].contains(INVENTORY_CSV),
        "{}",
        report.findings[2]
    );
    assert!(
        report.findings[3].contains("`Twin` names 2 inventory rows"),
        "{}",
        report.findings[3]
    );
    assert!(
        report.findings[4].contains("line 8: `Closed` is `built` in the inventory; delete the row"),
        "{}",
        report.findings[4]
    );
    // Both rows named `Twin` are open as far as the inventory goes; the table row is the problem.
    assert_eq!((report.open, report.alpha_rows), (2, 4));
}

/// The table shrinks: a row that closed keeps no entry, and a name is named once.
#[test]
fn a_closed_row_keeps_no_alpha_entry_and_a_name_is_named_once() {
    let stale = alpha_table(&[("A", "parked")]);
    let report = feature_inventory::check_inventory(&inventory(&[("A", "parked")]), Some(stale.as_str()));
    assert_eq!(codes(&report), ["alpha_row_closed"]);

    let twice = alpha_table(&[("A", "partial"), ("A", "partial")]);
    let report = feature_inventory::check_inventory(&inventory(&[("A", "partial")]), Some(twice.as_str()));
    assert_eq!(
        codes(&report),
        ["open_row_not_in_alpha_table", "alpha_row_duplicate"]
    );
    assert!(
        report.findings[1].contains("line 6: `A` is named twice"),
        "{}",
        report.findings[1]
    );
}

/// An inventory with no open row needs no alpha table; an empty table is fine beside none.
#[test]
fn a_closed_inventory_needs_no_alpha_table() {
    let rows = [("A", "built"), ("B", "parked")];
    for table in [None, Some(alpha_table(&[]))] {
        let report = feature_inventory::check_inventory(&inventory(&rows), table.as_deref());
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        assert_eq!(
            report.summary(),
            "2 rows: built 1, parked 1, open 0; the alpha table names 0"
        );
    }
}

/// The inventory is read by RFC 4180: a BOM, CRLF, a quoted name with a comma and a doubled
/// quote. The table's `Inventory row` cell is that name character for character, and `\|` in a
/// table cell is a pipe.
#[test]
fn a_quoted_name_matches_character_for_character() {
    let inventory = concat!(
        "\u{feff}name,area,status,documented,owner,kind,notes\r\n",
        "\"Spec 61: Starter content, the sample game\"\"s\",spec,partial,x,y,z,w\r\n",
        "\"a | b\",spec,partial,x,y,z,w\r\n",
    );
    let table = concat!(
        "| Id | Inventory row | Status | What is still missing | Closes with | By |\n",
        "|---|---|---|---|---|---|\n",
        "| FI-14 | Spec 61: Starter content, the sample game\"s | partial | a gap | a lane | v0.9.0 |\n",
        "| FI-99 | a \\| b | partial | a gap | a lane | v0.9.0 |\n",
    );
    let report = feature_inventory::check_inventory(inventory, Some(table));
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_eq!((report.open, report.alpha_rows), (2, 2));

    // One character apart is two rows: the table's row is not in the inventory, and the
    // inventory's is not named.
    let apart = alpha_table(&[("Spec 61: Starter content, the sample games", "partial")]);
    let report = feature_inventory::check_inventory(
        &inventory[..inventory.find("\"a | b\"").unwrap_or(0)],
        Some(apart.as_str()),
    );
    assert_eq!(
        codes(&report),
        ["open_row_not_in_alpha_table", "alpha_row_not_in_inventory"]
    );
}

/// Malformed text is a finding with its line, never a panic. The inventory's findings stay
/// complete when the table is malformed.
#[test]
fn malformed_text_is_a_finding_with_its_line() {
    let bad_inventories: [(&str, &str); 5] = [
        ("", "the inventory has no header row"),
        ("name,area,status\n", "the inventory has a header and no rows"),
        ("name,area\nA,area\n", "the inventory has no `status` column"),
        ("name,area,status\nA,area\n", "line 2: 2 cells, the header has 3"),
        ("name,area,status\nA,area,\"open\n", "a quoted field never closes"),
    ];
    for (text, expected) in bad_inventories {
        let report = feature_inventory::check_inventory(text, None);
        assert_eq!(codes(&report), ["malformed_inventory"], "{text:?}");
        assert!(
            report.findings[0].contains(expected),
            "{:?} lacks `{expected}`",
            report.findings[0]
        );
    }

    let both = feature_inventory::check_inventory("", Some("no table here"));
    assert_eq!(codes(&both), ["malformed_inventory", "malformed_alpha_table"]);

    let bad_tables: [(&str, &str); 6] = [
        (
            "no table here",
            "no table has the Id, Inventory row, Status columns",
        ),
        (
            "| A | B |\n|---|---|\n| 1 | 2 |\n\n| Id | Inventory row | Status | Gap | Lane | By |\n",
            "line 1: a table precedes the alpha table",
        ),
        (
            "| Id | Inventory row | Status |\n| FI-00 | A | partial |\n",
            "line 2: the header is not followed by a column-rule row",
        ),
        (
            "| Id | Inventory row | Status |\n",
            "line 1: the header has no rows under it",
        ),
        (
            "| Id | Inventory row | Status | Gap | Lane | By |\n|---|---|---|---|---|---|\n| FI | A | partial | a gap |  | v |\n",
            "line 3: a cell is empty",
        ),
        (
            "| Id | Inventory row | Status |\n|---|---|---|\n| FI | A | partial |\n\n| Id | Inventory row | Status |\n|---|---|---|\n",
            "line 5: a second table follows the alpha table",
        ),
    ];
    let good = inventory(&[("A", "partial"), ("B", "deferred")]);
    for (table, expected) in bad_tables {
        let report = feature_inventory::check_inventory(&good, Some(table));
        assert_eq!(
            codes(&report),
            ["unknown_status", "malformed_alpha_table"],
            "{table}"
        );
        assert!(
            report.findings[1].contains(expected),
            "{:?} lacks `{expected}`",
            report.findings[1]
        );
    }
    // A ragged table row names its line and the two widths.
    let ragged = "| Id | Inventory row | Status | Gap |\n|---|---|---|---|\n| FI | A | partial |\n";
    let report = feature_inventory::check_inventory(&good, Some(ragged));
    assert_eq!(codes(&report), ["unknown_status", "malformed_alpha_table"]);
    assert!(
        report.findings[1].contains("line 3: 3 cells, the header has 4"),
        "{}",
        report.findings[1]
    );
}

/// A tree without an inventory (a test fixture) has no finding from the hook; one with a good
/// inventory has none; one with an open row and no alpha table has one, with the prefix
/// `book-check` prints.
#[test]
fn book_check_errors_follow_the_inventory_under_the_root() {
    let dir = TempDir::new("feature-inventory-hook");
    write(&dir, EXPORT_MANIFEST, "# private manifest\n");
    assert!(
        feature_inventory::book_check_errors(&dir).is_empty(),
        "no inventory, no error"
    );

    write(
        &dir,
        INVENTORY_CSV,
        &inventory(&[("A", "built"), ("B", "parked")]),
    );
    assert!(feature_inventory::book_check_errors(&dir).is_empty());

    write(&dir, INVENTORY_CSV, &inventory(&[("A", "partial")]));
    let errors = feature_inventory::book_check_errors(&dir);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("feature-inventory: open_row_not_in_alpha_table: line 2: `A` is partial and "),
        "{}",
        errors[0]
    );

    write(&dir, ALPHA_TABLE, &alpha_table(&[("A", "partial")]));
    assert!(
        feature_inventory::book_check_errors(&dir).is_empty(),
        "the table names it"
    );

    write(&dir, ALPHA_TABLE, "");
    let errors = feature_inventory::book_check_errors(&dir);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("malformed_alpha_table"), "{}", errors[0]);
}

/// A public export ships the inventory without the alpha table and without the export manifest:
/// its `partial` rows are open and pass, while a retired status still fails. The same tree with the
/// manifest is the repository, where a missing table fails.
#[test]
fn a_public_export_checks_statuses_without_the_alpha_table() {
    let dir = TempDir::new("feature-inventory-export");
    write(
        &dir,
        INVENTORY_CSV,
        &inventory(&[("A", "built"), ("B", "partial"), ("C", "parked")]),
    );
    let report = feature_inventory::check(&dir).expect("read the inventory");
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_eq!(
        (report.built, report.parked, report.open, report.alpha_rows),
        (1, 1, 1, 0)
    );
    assert!(feature_inventory::book_check_errors(&dir).is_empty());

    write(
        &dir,
        INVENTORY_CSV,
        &inventory(&[("A", "deferred"), ("B", "partial")]),
    );
    let errors = feature_inventory::book_check_errors(&dir);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("feature-inventory: unknown_status: line 2: `A` is `deferred`"),
        "{}",
        errors[0]
    );

    write(&dir, INVENTORY_CSV, &inventory(&[("B", "partial")]));
    write(&dir, EXPORT_MANIFEST, "# private manifest\n");
    let errors = feature_inventory::book_check_errors(&dir);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("feature-inventory: open_row_not_in_alpha_table: line 2: `B` is partial and "),
        "{}",
        errors[0]
    );
}

/// A book that passes `book-check`, in a fresh temp tree, without an inventory.
fn passing_book() -> TempDir {
    let dir = TempDir::new("feature-inventory-book");
    write(
        &dir,
        "book/SUMMARY.md",
        "# Summary\n\n- [Protocol](agents/protocol.md)\n- [Coverage](COVERAGE.md)\n",
    );
    let mut coverage =
        String::from("## Agent protocol methods\n\n| Method | MCP tool | Agent page |\n|---|---|---|\n");
    for method in regia_agent::schema::METHODS {
        let _ = writeln!(
            coverage,
            "| `{}` | `{}` | [protocol](agents/protocol.md) |",
            method.name, method.tool
        );
    }
    write(&dir, "book/COVERAGE.md", &coverage);
    let mut protocol = String::from("# Protocol\n\n");
    for method in regia_agent::schema::METHODS {
        let _ = writeln!(protocol, "`{}`\n", method.name);
    }
    write(&dir, "book/agents/protocol.md", &protocol);
    write(
        &dir,
        "book/anchor-baseline.json",
        "{\"format_version\": 1, \"rows\": []}\n",
    );
    dir
}

/// The wiring: `book-check` passes the book without an inventory and fails it once an inventory
/// with a retired status is under the same root. Nothing else differs between the two runs.
///
/// The success side of an inventory goes through `book_check_errors` above: on a line whose
/// manual renders the catalog from the inventory, a two-row fixture inventory has other findings
/// of its own.
#[test]
fn book_check_fails_on_a_retired_status_under_its_root() {
    let dir = passing_book();
    assert_eq!(book::run(&dir).expect("run"), ExitCode::SUCCESS);
    write(&dir, INVENTORY_CSV, &inventory(&[("A", "deferred")]));
    assert_eq!(book::run(&dir).expect("run"), ExitCode::FAILURE);
}
