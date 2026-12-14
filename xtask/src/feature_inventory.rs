// SPDX-License-Identifier: MPL-2.0
//! `feature-inventory`: the status vocabulary of the feature inventory and the alpha table that
//! names the rows still open (ADR-11187). `book-check` runs it.
//!
//! The inventory, `docs/manual/feature-inventory.csv`, is source: `cargo xtask manual` renders the
//! manual's feature catalog from it, one row per user-visible feature. A row's `status` cell is
//! one of:
//!
//! - `built`: the feature is in the tree and a book page documents it.
//! - `parked`: the owner parked the gap the row names; it is not part of this version.
//! - `partial`: a named gap is still open.
//!
//! A `partial` row must also be a row of the alpha table, `docs/plans/feature-inventory-alpha.md`:
//! a markdown table whose `Inventory row` cell is the inventory `name` cell, character for
//! character, and whose `Status` cell repeats the inventory status. Its other cells say what is
//! still missing, which tracking task or ruling closes the row, and by which version. Every cell of a
//! table row is filled, and the document holds that one table.
//!
//! The check fails on any other status, on a `partial` row the table does not name, and on a
//! table row whose inventory row is gone, ambiguous or no longer `partial` (a stale entry). The
//! open rows are therefore exactly the alpha table, and a change that closes a row changes its
//! status and deletes its table row in the same commit.
//!
//! The public export leaves out `docs/plans/` and the export manifest `xtask/public-export.toml`
//! (ADR-12426). A tree with neither the manifest nor the alpha table is such an export: it is a
//! snapshot of a revision that passed this check, so only the status vocabulary is checked there and
//! its `partial` rows count as open. A tree with the manifest and no table is a repository whose table
//! is missing, and fails.
//!
//! Dev tool only: nothing here runs the engine.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;

/// The feature inventory, relative to the repository root.
pub const INVENTORY_CSV: &str = "docs/manual/feature-inventory.csv";

/// The alpha table, relative to the repository root.
pub const ALPHA_TABLE: &str = "docs/plans/feature-inventory-alpha.md";

/// The private manifest of the public export; an exported tree has neither it nor [`ALPHA_TABLE`].
pub const EXPORT_MANIFEST: &str = "xtask/public-export.toml";

/// The columns of the alpha table the check reads. The table may hold more.
const ALPHA_COLUMNS: [&str; 3] = ["Id", "Inventory row", "Status"];

/// A status the inventory may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// In the tree and documented.
    Built,
    /// Parked by the owner.
    Parked,
    /// A named gap is still open; the alpha table names the row.
    Partial,
}

impl Status {
    /// The status a `status` cell spells, or `None` for any other text.
    fn parse(text: &str) -> Option<Self> {
        match text {
            "built" => Some(Self::Built),
            "parked" => Some(Self::Parked),
            "partial" => Some(Self::Partial),
            _ => None,
        }
    }

    /// How the status is spelled in the inventory.
    fn name(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Parked => "parked",
            Self::Partial => "partial",
        }
    }
}

/// One CSV record and the 1-based line it starts on.
struct Record {
    line: usize,
    cells: Vec<String>,
}

/// One inventory row: the cells the check reads, and the line the record starts on.
struct InventoryRow {
    name: String,
    status: String,
    line: usize,
}

/// One row of the alpha table.
struct AlphaRow {
    name: String,
    status: String,
    line: usize,
}

/// What a check found. [`Report::findings`] is empty when the inventory passes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    /// Inventory rows read.
    pub rows: usize,
    /// Rows whose status is `built`.
    pub built: usize,
    /// Rows whose status is `parked`.
    pub parked: usize,
    /// Rows whose status is `partial` and which the alpha table names, once, as `partial`.
    pub open: usize,
    /// Rows of the alpha table.
    pub alpha_rows: usize,
    /// Every finding: the inventory's first, then the table's, each starting with its code and
    /// a colon.
    pub findings: Vec<String>,
}

impl Report {
    /// One line for a check's output: the rows by status and the size of the alpha table.
    pub fn summary(&self) -> String {
        format!(
            "{} rows: built {}, parked {}, open {}; the alpha table names {}",
            self.rows, self.built, self.parked, self.open, self.alpha_rows
        )
    }
}

/// Splits CSV text into records: RFC 4180 section 2 quoting (a quoted field holds commas, line
/// breaks and a doubled quote), an optional UTF-8 BOM, and LF or CRLF line ends. Blank lines are
/// dropped. Errors on a quote that never closes.
fn csv_records(text: &str) -> Result<Vec<Record>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut records = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut line = 1;
    let mut start = 1;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                if ch == '\n' {
                    line += 1;
                }
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => quoted = true,
            ',' => record.push(std::mem::take(&mut field)),
            '\n' | '\r' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                record.push(std::mem::take(&mut field));
                line += 1;
                // A blank line is one empty cell; it is dropped, not carried into the next record.
                let cells = std::mem::take(&mut record);
                let blank = cells.len() == 1 && cells[0].is_empty();
                if !blank {
                    records.push(Record { line: start, cells });
                }
                start = line;
            }
            _ => field.push(ch),
        }
    }
    if quoted {
        return Err("a quoted field never closes".to_string());
    }
    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(Record {
            line: start,
            cells: record,
        });
    }
    Ok(records)
}

/// The inventory rows of `text`. Errors when a column is missing, a record is ragged, the text is
/// not CSV, or the header has no rows under it.
fn parse_inventory(text: &str) -> Result<Vec<InventoryRow>, String> {
    let records = csv_records(text)?;
    let Some(header) = records.first() else {
        return Err("the inventory has no header row".to_string());
    };
    let column = |name: &str| {
        header
            .cells
            .iter()
            .position(|cell| cell == name)
            .ok_or_else(|| format!("the inventory has no `{name}` column"))
    };
    let name_at = column("name")?;
    let status_at = column("status")?;
    let width = header.cells.len();
    let mut rows = Vec::with_capacity(records.len().saturating_sub(1));
    for record in &records[1..] {
        if record.cells.len() != width {
            return Err(format!(
                "line {}: {} cells, the header has {width}",
                record.line,
                record.cells.len()
            ));
        }
        rows.push(InventoryRow {
            name: record.cells[name_at].clone(),
            status: record.cells[status_at].clone(),
            line: record.line,
        });
    }
    if rows.is_empty() {
        return Err("the inventory has a header and no rows".to_string());
    }
    Ok(rows)
}

/// The cells of a markdown table row: the text between the outer pipes, split on unescaped
/// pipes, each trimmed, with `\|` read as a pipe. Empty when the line is not a table row.
fn table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let Some(inner) = trimmed.strip_prefix('|') else {
        return Vec::new();
    };
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            if ch != '|' {
                cell.push('\\');
            }
            cell.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            cells.push(cell.trim().to_string());
            cell.clear();
        } else {
            cell.push(ch);
        }
    }
    cells.push(cell.trim().to_string());
    cells
}

/// Whether a table row is a column-rule row (`---`, `:--:`).
fn is_separator(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|cell| !cell.is_empty() && cell.chars().all(|c| "-: ".contains(c)))
}

/// Where the `Inventory row` and `Status` columns stand in a table header that also has `Id`.
/// `None` when the line is not a table row or lacks one of the three.
fn alpha_header(line: &str) -> Option<(usize, usize)> {
    let cells = table_cells(line);
    let at = |name: &str| cells.iter().position(|cell| cell == name);
    at(ALPHA_COLUMNS[0])?;
    Some((at(ALPHA_COLUMNS[1])?, at(ALPHA_COLUMNS[2])?))
}

/// The rows of the alpha table in `text`: the document's one table, whose header has the three
/// read columns, a column-rule row under it, and data rows with every cell filled.
fn parse_alpha_table(text: &str) -> Result<Vec<AlphaRow>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let columns = ALPHA_COLUMNS.join(", ");
    let mut header = None;
    for (index, line) in lines.iter().enumerate() {
        if let Some(at) = alpha_header(line) {
            header = Some((index, at));
            break;
        }
        if !table_cells(line).is_empty() {
            return Err(format!(
                "line {}: a table precedes the alpha table; its header needs the {columns} columns",
                index + 1
            ));
        }
    }
    let Some((header_at, (name_at, status_at))) = header else {
        return Err(format!("no table has the {columns} columns"));
    };
    let width = table_cells(lines[header_at]).len();
    match lines.get(header_at + 1) {
        Some(rule) if is_separator(&table_cells(rule)) => {}
        Some(_) => {
            return Err(format!(
                "line {}: the header is not followed by a column-rule row",
                header_at + 2
            ));
        }
        None => return Err(format!("line {}: the header has no rows under it", header_at + 1)),
    }
    let mut rows = Vec::new();
    let mut ended = false;
    for (index, line) in lines.iter().enumerate().skip(header_at + 2) {
        let cells = table_cells(line);
        if cells.is_empty() {
            ended = true;
            continue;
        }
        if ended {
            return Err(format!(
                "line {}: a second table follows the alpha table",
                index + 1
            ));
        }
        if cells.len() != width {
            return Err(format!(
                "line {}: {} cells, the header has {width}",
                index + 1,
                cells.len()
            ));
        }
        if cells.iter().any(String::is_empty) {
            return Err(format!("line {}: a cell is empty", index + 1));
        }
        rows.push(AlphaRow {
            name: cells[name_at].clone(),
            status: cells[status_at].clone(),
            line: index + 1,
        });
    }
    Ok(rows)
}

/// Checks inventory text against the alpha table (`None` when the table file is absent).
///
/// The findings are complete for the inventory even when the table is malformed; a malformed
/// inventory stops the check, since nothing can be matched against it.
pub fn check_inventory(inventory: &str, alpha_table: Option<&str>) -> Report {
    check_rows(inventory, alpha_table, false)
}

/// Checks inventory text in a public export, which ships without the alpha table: the status
/// vocabulary only, every `partial` row counted as open.
pub fn check_exported_inventory(inventory: &str) -> Report {
    check_rows(inventory, None, true)
}

/// The check. `exported` skips the alpha table: `partial` rows count as open without a table row.
fn check_rows(inventory: &str, alpha_table: Option<&str>, exported: bool) -> Report {
    let mut report = Report::default();
    let rows = match parse_inventory(inventory) {
        Ok(rows) => rows,
        Err(error) => {
            report.findings.push(format!("malformed_inventory: {error}"));
            if let Some(text) = alpha_table
                && let Err(error) = parse_alpha_table(text)
            {
                report.findings.push(format!("malformed_alpha_table: {error}"));
            }
            return report;
        }
    };
    report.rows = rows.len();

    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        by_name.entry(row.name.as_str()).or_default().push(index);
        match Status::parse(&row.status) {
            None => report.findings.push(format!(
                "unknown_status: line {}: `{}` is `{}`, which is not a status; use built, parked or partial",
                row.line, row.name, row.status
            )),
            Some(Status::Built) => report.built += 1,
            Some(Status::Parked) => report.parked += 1,
            Some(Status::Partial) => {}
        }
    }

    let alpha = match alpha_table {
        None => Vec::new(),
        Some(text) => match parse_alpha_table(text) {
            Ok(rows) => rows,
            Err(error) => {
                report.findings.push(format!("malformed_alpha_table: {error}"));
                return report;
            }
        },
    };
    report.alpha_rows = alpha.len();

    let mut table_findings = Vec::new();
    let mut named: BTreeMap<&str, Vec<&AlphaRow>> = BTreeMap::new();
    for (index, row) in alpha.iter().enumerate() {
        if alpha[..index].iter().any(|other| other.name == row.name) {
            table_findings.push(format!(
                "alpha_row_duplicate: line {}: `{}` is named twice",
                row.line, row.name
            ));
        }
        named.entry(row.name.as_str()).or_default().push(row);
    }

    for row in &rows {
        if row.status != Status::Partial.name() {
            continue;
        }
        if exported {
            report.open += 1;
            continue;
        }
        let named_once = matches!(
            named.get(row.name.as_str()).map(Vec::as_slice),
            Some([only]) if only.status == Status::Partial.name()
        );
        if named_once {
            report.open += 1;
        } else {
            let table = if alpha_table.is_none() {
                format!("{ALPHA_TABLE} is missing")
            } else {
                format!("{ALPHA_TABLE} does not name it as partial")
            };
            report.findings.push(format!(
                "open_row_not_in_alpha_table: line {}: `{}` is partial and {table}",
                row.line, row.name
            ));
        }
    }

    for row in &alpha {
        match by_name.get(row.name.as_str()).map(Vec::as_slice) {
            None => table_findings.push(format!(
                "alpha_row_not_in_inventory: line {}: `{}` is not a row of {INVENTORY_CSV}",
                row.line, row.name
            )),
            Some([only]) => {
                let inventory_row = &rows[*only];
                if inventory_row.status != row.status {
                    table_findings.push(format!(
                        "alpha_row_status_mismatch: line {}: the table says `{}`, the inventory (line {}) says `{}`",
                        row.line, row.status, inventory_row.line, inventory_row.status
                    ));
                } else if row.status != Status::Partial.name() {
                    table_findings.push(format!(
                        "alpha_row_closed: line {}: `{}` is `{}` in the inventory; delete the row",
                        row.line, row.name, row.status
                    ));
                }
            }
            Some(many) => table_findings.push(format!(
                "alpha_row_ambiguous: line {}: `{}` names {} inventory rows",
                row.line,
                row.name,
                many.len()
            )),
        }
    }
    report.findings.append(&mut table_findings);
    report
}

/// Reads the inventory and, when present, the alpha table under `root`, and checks them; a public
/// export (no alpha table and no [`EXPORT_MANIFEST`]) gets [`check_exported_inventory`]. Errors
/// when the inventory cannot be read.
pub fn check(root: &Path) -> anyhow::Result<Report> {
    let path = root.join(INVENTORY_CSV);
    let inventory = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let alpha_path = root.join(ALPHA_TABLE);
    let alpha_table = match std::fs::read_to_string(&alpha_path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("reading {}", alpha_path.display())),
    };
    if alpha_table.is_none() && !root.join(EXPORT_MANIFEST).exists() {
        return Ok(check_exported_inventory(&inventory));
    }
    Ok(check_inventory(&inventory, alpha_table.as_deref()))
}

/// The errors `book-check` reports for the inventory under `root`. A tree without an inventory
/// (a test fixture) has none; a tree with one has its findings.
pub fn book_check_errors(root: &Path) -> Vec<String> {
    if !root.join(INVENTORY_CSV).is_file() {
        return Vec::new();
    }
    let mut errors = Vec::new();
    match check(root) {
        Ok(report) => {
            for finding in report.findings {
                errors.push(format!("feature-inventory: {finding}"));
            }
        }
        Err(error) => errors.push(format!("feature-inventory: {error:#}")),
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `csv_records` reads RFC 4180 text: a BOM, a quoted field with a comma, a doubled quote
    /// and an embedded CRLF, a final record without a line break, dropped blank lines, and the
    /// line each record starts on.
    #[test]
    fn csv_records_follow_rfc_4180() {
        let text = "\u{feff}name,note\r\na,\"b, c\"\"d\r\ne\"\r\n\r\nf,g\n\n";
        let records = csv_records(text).expect("valid csv");
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].line, 1);
        assert_eq!(records[0].cells, ["name", "note"]);
        assert_eq!(records[1].line, 2);
        assert_eq!(records[1].cells, ["a", "b, c\"d\r\ne"]);
        assert_eq!(records[2].line, 5);
        assert_eq!(records[2].cells, ["f", "g"]);
        assert!(csv_records("a,\"b").is_err(), "a quote that never closes");
        assert!(
            csv_records("").unwrap_or_default().is_empty(),
            "no text, no record"
        );
    }

    /// Table cells are trimmed, an escaped pipe stays a pipe, and a line without pipes is no row.
    #[test]
    fn table_cells_split_on_unescaped_pipes() {
        assert_eq!(table_cells(r"| a | `b\|c` |"), ["a", "`b|c`"]);
        assert_eq!(table_cells("| a | `b|c` |"), ["a", "`b", "c`"]);
        assert_eq!(table_cells("|---|:-:|"), ["---", ":-:"]);
        assert!(table_cells("prose, not a table").is_empty());
        assert!(is_separator(&["---".to_string(), ":--:".to_string()]));
        assert!(!is_separator(&["---".to_string(), String::new()]));
        assert!(!is_separator(&[]));
    }
}
