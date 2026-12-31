// SPDX-License-Identifier: MPL-2.0
//! The Bulk Edit grid's round trip through a spreadsheet (ADR-16856).
//!
//! An export is tab-separated text that knows where it came from. Its first line names the
//! component and the columns; the first cell of every other line names the row:
//!
//! ```text
//! row:game::Health   (row name)   current   max
//! guid:0b6e…         Scout        12.0      40.0
//! ```
//!
//! An import matches rows by that key and columns by their header, so lines and columns may be
//! sorted, moved or removed outside. Each cell is checked by itself: the ones that fit are written
//! as one undo step, and the [`ImportReport`] accounts for every cell. This differs from a paste,
//! which has no keys to match by and refuses the whole block when one value does not fit.

use std::collections::{HashMap, HashSet};

use super::*;

/// What the header's first cell starts with; the component's type path follows.
const KEY_PREFIX: &str = "row:";
/// The header of the readable name column, which an import ignores.
const NAME_HEADER: &str = "(row name)";
/// The header of the column that holds a whole component (its path is empty).
const WHOLE_HEADER: &str = "(value)";
/// Entries of each report list the agent answer carries; the counts are always complete.
pub const MAX_LISTED: usize = 200;

/// Why a cell was not written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProblemOutcome {
    /// There was nothing to write or nowhere to write it.
    Skipped,
    /// The text named a value the row could not take.
    Failed,
}

impl ProblemOutcome {
    /// `skipped` or `failed`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

/// One cell an import wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportChange {
    /// The table line as a spreadsheet numbers it (the header is 1).
    pub line: usize,
    /// The row.
    pub row: RowKey,
    /// The column path.
    pub column: String,
    /// The cell's text before.
    pub before: String,
    /// The cell's text after.
    pub after: String,
}

/// Cells an import did not write, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportProblem {
    /// The table line as a spreadsheet numbers it (the header is 1).
    pub line: usize,
    /// The row's key as the text has it (empty for a whole column).
    pub row: String,
    /// The column header (`None` when it is the whole line).
    pub column: Option<String>,
    /// Skipped or failed.
    pub outcome: ProblemOutcome,
    /// Stable code (`bulk_edit_*`).
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
    /// How many cells this covers.
    pub cells: usize,
}

/// What an import did. `applied + unchanged + skipped + failed == cells`, and the problems' cells
/// add up to `skipped + failed`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Value cells in the text (the key and name columns are not counted).
    pub cells: usize,
    /// Cells whose value was changed.
    pub applied: usize,
    /// Cells that already held the value.
    pub unchanged: usize,
    /// Cells with nothing to write or nowhere to write it.
    pub skipped: usize,
    /// Cells whose row or value was refused.
    pub failed: usize,
    /// Undo entries after the import.
    pub undo_depth: usize,
    /// The applied cells, in the text's order.
    pub changes: Vec<ImportChange>,
    /// The skipped and failed cells, in the text's order (whole columns first).
    pub problems: Vec<ImportProblem>,
}

impl ImportReport {
    fn problem(&mut self, problem: ImportProblem) {
        match problem.outcome {
            ProblemOutcome::Skipped => self.skipped += problem.cells,
            ProblemOutcome::Failed => self.failed += problem.cells,
        }
        self.problems.push(problem);
    }

    /// The report as the agent gets it.
    fn json(&self) -> Value {
        let changes: Vec<Value> = self
            .changes
            .iter()
            .take(MAX_LISTED)
            .map(|c| {
                json!({
                    "line": c.line,
                    "row": c.row.json(),
                    "column": c.column,
                    "before": c.before,
                    "after": c.after,
                })
            })
            .collect();
        let problems: Vec<Value> = self
            .problems
            .iter()
            .take(MAX_LISTED)
            .map(|p| {
                json!({
                    "line": p.line,
                    "row": p.row,
                    "column": p.column,
                    "outcome": p.outcome.as_str(),
                    "code": p.code,
                    "message": p.message,
                    "cells": p.cells,
                })
            })
            .collect();
        json!({
            "cells": self.cells,
            "applied": self.applied,
            "unchanged": self.unchanged,
            "skipped": self.skipped,
            "failed": self.failed,
            "undo_depth": self.undo_depth,
            "changes_omitted": self.changes.len() - changes.len(),
            "problems_omitted": self.problems.len() - problems.len(),
            "changes": changes,
            "problems": problems,
        })
    }
}

/// The keys of the grid's rows, in row order: an entity's GUID when it has one no other row
/// shares, else its id (which only this session knows), or an asset's path.
fn row_keys(world: &World, grid: &Grid) -> Vec<String> {
    let guid = |key: &RowKey| match key {
        RowKey::Entity(bits) => crate::command::resolve_entity(world, *bits)
            .and_then(|entity| world.get::<regia_scene::prelude::EntityGuid>(entity))
            .map(|guid| guid.0),
        RowKey::Asset(_) => None,
    };
    let guids: Vec<_> = grid.rows.iter().map(guid).collect();
    let mut uses = HashMap::new();
    for guid in guids.iter().flatten() {
        *uses.entry(*guid).or_insert(0_usize) += 1;
    }
    grid.rows
        .iter()
        .zip(guids)
        .map(|(key, guid)| match (key, guid) {
            (RowKey::Asset(path), _) => path.clone(),
            (RowKey::Entity(_), Some(guid)) if uses.get(&guid) == Some(&1) => format!("guid:{guid}"),
            (RowKey::Entity(bits), _) => format!("id:{bits}"),
        })
        .collect()
}

fn header_of(path: &str) -> &str {
    if path.is_empty() { WHOLE_HEADER } else { path }
}

/// The grid as tab-separated text an [`import_tsv`] reads back: the rows in view, in view order,
/// with `columns` (default: the shown ones; any of the grid's available columns).
///
/// # Errors
/// `bulk_edit_not_open`, `bulk_edit_bad_column`.
pub fn export_tsv(world: &mut World, columns: Option<&[String]>) -> Result<String, PanelError> {
    let mut grid = take_grid(world)?;
    let result = export_from(world, &mut grid, columns);
    put_grid(world, grid);
    result.map(|(text, _)| text)
}

/// [`export_tsv`] of a grid taken out of the panel; also returns the number of rows.
pub(super) fn export_from(
    world: &World,
    grid: &mut Grid,
    columns: Option<&[String]>,
) -> Result<(String, usize), PanelError> {
    let paths: Vec<String> = match columns {
        Some(wanted) => default_columns(&grid.available, Some(wanted))?
            .into_iter()
            .map(|column| column.path)
            .collect(),
        None => grid.shown().iter().map(|c| c.path.clone()).collect(),
    };
    let distinct: HashSet<&String> = paths.iter().collect();
    if paths.is_empty() || distinct.len() != paths.len() {
        return Err(err(
            "bulk_edit_bad_column",
            "an export needs at least one column, each named once",
        ));
    }
    let order = view_order(world, grid)?;
    let keys = row_keys(world, grid);
    let registry = registry_of(world)?;
    let registry = registry.read();
    let mut table = Vec::with_capacity(order.len() + 1);
    let mut header = vec![format!("{KEY_PREFIX}{}", grid.component), NAME_HEADER.to_owned()];
    header.extend(paths.iter().map(|path| header_of(path).to_owned()));
    table.push(header);
    for &row in &order {
        let mut cells = vec![keys[row].clone(), row_label(world, &grid.rows[row])];
        cells.extend(
            paths
                .iter()
                .map(|path| read_cell_text(world, &registry, grid, row, path).unwrap_or_default()),
        );
        table.push(cells);
    }
    Ok((write_tsv(&table), order.len()))
}

/// Writes the cells of an edited export back, as one undo step, and reports every cell. Rows are
/// found by key among all of the grid's rows (also those the filter hides) and columns by header.
///
/// A cell is **unchanged** when it holds the text an export would write or a value equal to the
/// current one, **skipped** when it is blank (a string field takes a blank cell as an empty
/// string), missing, in a column the grid does not have or on an entity without the component,
/// and **failed** when its row or value is refused. The other cells are **applied**.
///
/// # Errors
/// `bulk_edit_not_open`, `bulk_edit_bad_header` (no `row:` column, no value column, or a column
/// named twice) and `bulk_edit_wrong_component`. Nothing is written then.
pub fn import_tsv(world: &mut World, text: &str) -> Result<ImportReport, PanelError> {
    let mut grid = take_grid(world)?;
    let result = import_into(world, &mut grid, text);
    put_grid(world, grid);
    result
}

/// [`import_tsv`] into a grid taken out of the panel.
#[tracing::instrument(target = "regia_editor", skip_all, name = "bulk_edit_import")]
pub(super) fn import_into(
    world: &mut World,
    grid: &mut Grid,
    text: &str,
) -> Result<ImportReport, PanelError> {
    let table = parse_tsv(text.strip_prefix('\u{feff}').unwrap_or(text));
    let (writes, mut report) = {
        let registry = registry_of(world)?;
        let registry = registry.read();
        let header = Header::read(&table, grid)?;
        let mut check = Check {
            world,
            registry: &registry,
            grid,
            writes: Vec::new(),
            asset_undo: Vec::new(),
            report: ImportReport::default(),
        };
        check.table(&table, &header);
        check.finish()
    };
    if writes.is_empty() {
        report.undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
        return Ok(report);
    }
    let label = format!("Import {} cells", writes.len());
    report.undo_depth = commit(world, grid, writes, &label, false)?.undo_depth;
    Ok(report)
}

/// The columns of an imported table.
struct Header {
    /// Index of the `row:` column.
    key: usize,
    /// Value columns the grid has: index, path.
    known: Vec<(usize, String)>,
    /// Value columns the grid does not have: index, header text.
    unknown: Vec<(usize, String)>,
    /// Cells in the header line.
    width: usize,
}

impl Header {
    fn read(table: &[Vec<String>], grid: &Grid) -> Result<Self, PanelError> {
        let bad = |message: String| err("bulk_edit_bad_header", message);
        let line = table
            .first()
            .ok_or_else(|| bad("the text is empty; import an edited export".to_owned()))?;
        let mut header = Self {
            key: 0,
            known: Vec::new(),
            unknown: Vec::new(),
            width: line.len(),
        };
        let mut component = None;
        let mut seen = HashSet::new();
        for (index, cell) in line.iter().enumerate() {
            let name = cell.trim();
            if name.is_empty() || name == NAME_HEADER {
                continue;
            }
            if let Some(path) = name.strip_prefix(KEY_PREFIX) {
                if component.replace(path).is_some() {
                    return Err(bad(format!("the header has two `{KEY_PREFIX}` columns")));
                }
                header.key = index;
                continue;
            }
            if !seen.insert(name) {
                return Err(bad(format!("the header names the column `{name}` twice")));
            }
            let path = if name == WHOLE_HEADER { "" } else { name };
            if grid.available.iter().any(|a| a == path) {
                header.known.push((index, path.to_owned()));
            } else {
                header.unknown.push((index, name.to_owned()));
            }
        }
        let Some(component) = component else {
            return Err(bad(format!(
                "the first line has no `{KEY_PREFIX}<component>` column; import an edited export (a plain block of cells is pasted instead)"
            )));
        };
        if component != grid.component {
            return Err(err(
                "bulk_edit_wrong_component",
                format!(
                    "the text holds rows of `{component}`, the open grid shows `{}`",
                    grid.component
                ),
            ));
        }
        if header.known.is_empty() && header.unknown.is_empty() {
            return Err(bad("the header names no value column".to_owned()));
        }
        Ok(header)
    }
}

/// What checking one cell found.
enum Cell {
    Unchanged,
    Apply {
        value: Box<dyn PartialReflect>,
        before: String,
        after: String,
    },
    Problem(ProblemOutcome, &'static str, String),
}

/// Checks every cell of a table against the grid without changing the level.
struct Check<'a> {
    world: &'a World,
    registry: &'a TypeRegistry,
    grid: &'a mut Grid,
    writes: Vec<CellWrite>,
    /// Asset cells set while checking, to put back: document index, field, value before. A type
    /// may refuse a value only in combination with others, so an asset is checked by setting the
    /// cells one after the other, as the commit does.
    asset_undo: Vec<(usize, String, Value)>,
    report: ImportReport,
}

impl Check<'_> {
    fn table(&mut self, table: &[Vec<String>], header: &Header) {
        let lines: Vec<(usize, &Vec<String>)> = table
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, cells)| cells.iter().any(|cell| !cell.trim().is_empty()))
            .map(|(index, cells)| (index + 1, cells))
            .collect();
        if !lines.is_empty() {
            for (_, name) in &header.unknown {
                self.report.cells += lines.len();
                self.report.problem(ImportProblem {
                    line: 1,
                    row: String::new(),
                    column: Some(name.clone()),
                    outcome: ProblemOutcome::Skipped,
                    code: "bulk_edit_unknown_column",
                    message: format!("the grid has no column `{name}`"),
                    cells: lines.len(),
                });
            }
        }
        let rows = self.rows_by_key();
        let mut seen: HashMap<usize, usize> = HashMap::new();
        for (line, cells) in lines {
            self.extra_cells(line, cells, header);
            self.report.cells += header.known.len();
            let key = cells.get(header.key).map_or("", |cell| cell.trim());
            let refused = match rows.get(key) {
                None => Some((
                    "bulk_edit_unknown_row",
                    if key.is_empty() {
                        "the line has no row key".to_owned()
                    } else {
                        format!("the grid has no row `{key}`")
                    },
                )),
                Some(row) => seen.insert(*row, line).map(|first| {
                    // Keep pointing at the line that counts.
                    seen.insert(*row, first);
                    (
                        "bulk_edit_duplicate_row",
                        format!("line {first} already has the row `{key}`"),
                    )
                }),
            };
            match (refused, rows.get(key)) {
                (None, Some(&row)) => self.row(line, key, row, cells, header),
                (refused, _) => {
                    if !header.known.is_empty()
                        && let Some((code, message)) = refused
                    {
                        self.report.problem(ImportProblem {
                            line,
                            row: key.to_owned(),
                            column: None,
                            outcome: ProblemOutcome::Failed,
                            code,
                            message,
                            cells: header.known.len(),
                        });
                    }
                }
            }
        }
    }

    /// The grid's rows by every key that names one: the exported key and, for an entity, its id.
    fn rows_by_key(&self) -> HashMap<String, usize> {
        let mut rows = HashMap::with_capacity(self.grid.rows.len() * 2);
        for (row, key) in row_keys(self.world, self.grid).into_iter().enumerate() {
            rows.entry(key).or_insert(row);
            if let RowKey::Entity(bits) = &self.grid.rows[row] {
                rows.entry(format!("id:{bits}")).or_insert(row);
            }
        }
        rows
    }

    /// Reports the filled cells right of the header's last column.
    fn extra_cells(&mut self, line: usize, cells: &[String], header: &Header) {
        let extra = cells
            .iter()
            .skip(header.width)
            .filter(|cell| !cell.trim().is_empty())
            .count();
        if extra > 0 {
            self.report.cells += extra;
            self.report.problem(ImportProblem {
                line,
                row: cells.get(header.key).cloned().unwrap_or_default(),
                column: None,
                outcome: ProblemOutcome::Skipped,
                code: "bulk_edit_unknown_column",
                message: format!("{extra} cells are right of the header's last column"),
                cells: extra,
            });
        }
    }

    fn row(&mut self, line: usize, key: &str, row: usize, cells: &[String], header: &Header) {
        for (index, path) in &header.known {
            match self.cell(row, path, cells.get(*index).map(String::as_str)) {
                Cell::Unchanged => self.report.unchanged += 1,
                Cell::Apply { value, before, after } => {
                    self.report.applied += 1;
                    self.report.changes.push(ImportChange {
                        line,
                        row: self.grid.rows[row].clone(),
                        column: path.clone(),
                        before,
                        after,
                    });
                    self.writes.push(CellWrite {
                        row,
                        path: path.clone(),
                        input: CellInput::Value(value),
                    });
                }
                Cell::Problem(outcome, code, message) => self.report.problem(ImportProblem {
                    line,
                    row: key.to_owned(),
                    column: Some(header_of(path).to_owned()),
                    outcome,
                    code,
                    message,
                    cells: 1,
                }),
            }
        }
    }

    fn cell(&mut self, row: usize, path: &str, text: Option<&str>) -> Cell {
        use ProblemOutcome::{Failed, Skipped};
        let blank = || {
            Cell::Problem(
                Skipped,
                "bulk_edit_blank_cell",
                "the cell is blank; the value was kept".to_owned(),
            )
        };
        let Some(text) = text else {
            return blank();
        };
        let current = read_cell(self.world, self.grid, row, path);
        let before = current
            .as_ref()
            .map(|value| cell_text(self.registry, value.as_ref()))
            .unwrap_or_default();
        if text == before {
            return Cell::Unchanged;
        }
        let entity = match &self.grid.rows[row] {
            RowKey::Entity(bits) => match crate::command::resolve_entity(self.world, *bits) {
                Some(entity) => Some(entity),
                None => {
                    return Cell::Problem(
                        Failed,
                        "bulk_edit_entity_gone",
                        format!("entity {bits} does not exist"),
                    );
                }
            },
            RowKey::Asset(_) => None,
        };
        let Some(current) = current else {
            return Cell::Problem(
                Skipped,
                "bulk_edit_no_component",
                format!("the row has no `{}` here", self.grid.component),
            );
        };
        if text.trim().is_empty() && current.try_downcast_ref::<String>().is_none() {
            return blank();
        }
        let input = CellInput::Text(text.to_owned());
        let value = match parse_cell(self.registry, current.as_ref(), &input) {
            Ok(value) => value,
            Err(why) => return Cell::Problem(Failed, "bulk_edit_bad_value", why),
        };
        if current.reflect_partial_eq(value.as_ref()) == Some(true) {
            return Cell::Unchanged;
        }
        let refused = match entity {
            Some(entity) => regia_agent::require_not_feed_owned(self.world, entity)
                .err()
                .map(|e| ("bulk_edit_feed_owned", e.message)),
            None => self
                .try_asset(row, path, current.as_ref(), value.as_ref())
                .err()
                .map(|why| ("bulk_edit_bad_value", why)),
        };
        match refused {
            Some((code, message)) => Cell::Problem(Failed, code, message),
            None => Cell::Apply {
                after: cell_text(self.registry, value.as_ref()),
                value,
                before,
            },
        }
    }

    /// Sets the field of asset `row` for the rest of the check, or says why it is refused.
    fn try_asset(
        &mut self,
        row: usize,
        path: &str,
        before: &dyn PartialReflect,
        after: &dyn PartialReflect,
    ) -> Result<(), String> {
        let json = |value: &dyn PartialReflect| {
            serde_json::to_value(TypedReflectSerializer::new(value, self.registry)).map_err(|e| e.to_string())
        };
        let (before, after) = (json(before)?, json(after)?);
        let doc = self
            .grid
            .docs
            .get_mut(row)
            .ok_or_else(|| "the asset is not open".to_owned())?;
        doc.set_field(path, &after, self.registry)
            .map_err(|e| e.message)?;
        self.asset_undo.push((row, path.to_owned(), before));
        Ok(())
    }

    /// Puts the assets back as they were; the commit writes them through the undo stack.
    fn finish(self) -> (Vec<CellWrite>, ImportReport) {
        for (row, field, before) in self.asset_undo.iter().rev() {
            if let Some(doc) = self.grid.docs.get_mut(*row)
                && let Err(e) = doc.set_field(field, before, self.registry)
            {
                tracing::warn!(target: "regia_editor", "bulk edit import on {}: {}", doc.path, e.message);
            }
        }
        (self.writes, self.report)
    }
}

/// The text of a file a spreadsheet wrote: UTF-8, or UTF-16 with a byte order mark (what some
/// spreadsheets call "Unicode text").
fn decode_text(bytes: &[u8]) -> Result<String, PanelError> {
    let utf16 = |order: fn([u8; 2]) -> u16| {
        let (pairs, rest) = bytes[2..].as_chunks::<2>();
        rest.is_empty()
            .then(|| String::from_utf16(&pairs.iter().map(|pair| order(*pair)).collect::<Vec<_>>()).ok())
            .flatten()
    };
    let text = match bytes {
        [0xff, 0xfe, ..] => utf16(u16::from_le_bytes),
        [0xfe, 0xff, ..] => utf16(u16::from_be_bytes),
        _ => std::str::from_utf8(bytes).ok().map(str::to_owned),
    };
    text.ok_or_else(|| {
        err(
            "bulk_edit_bad_encoding",
            "the file is not UTF-8 or UTF-16 text; save it as tab-separated UTF-8",
        )
    })
}

/// Reads the file at `path` and imports it into `grid`.
pub(super) fn import_file(
    world: &mut World,
    grid: &mut Grid,
    path: &Path,
) -> Result<ImportReport, PanelError> {
    let bytes = std::fs::read(path)
        .map_err(|e| err("bulk_edit_file", format!("cannot read {}: {e}", path.display())))?;
    import_into(world, grid, &decode_text(&bytes)?)
}

/// Writes the export of `grid` to `path`; returns the number of rows.
pub(super) fn export_file(world: &World, grid: &mut Grid, path: &Path) -> Result<usize, PanelError> {
    let (text, rows) = export_from(world, grid, None)?;
    std::fs::write(path, text)
        .map_err(|e| err("bulk_edit_file", format!("cannot write {}: {e}", path.display())))?;
    Ok(rows)
}

/// `editor.bulk_edit_export`.
fn export_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let columns = strings_param(params, "columns")?;
    let mut grid = take_grid(world).map_err(|e| e.rpc(HINT))?;
    let result = export_from(world, &mut grid, columns.as_deref());
    put_grid(world, grid);
    let (tsv, rows) = result.map_err(|e| e.rpc(HINT))?;
    Ok(json!({ "tsv": tsv, "rows": rows }))
}

/// `editor.bulk_edit_import`.
fn import_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tsv = params
        .get("tsv")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("`tsv` is the edited text of an export"))?;
    let report = import_tsv(world, tsv).map_err(|e| e.rpc(HINT))?;
    Ok(report.json())
}

/// The export and import agent methods.
pub(super) fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.bulk_edit_export",
                tool: "bulk_edit_export",
                description: "The Bulk Edit grid as tab-separated text to edit outside and give back to editor.bulk_edit_import: a header line (row:<component>, (row name), the column paths), then the rows in view with a key in the first cell (guid:, id: or the asset path).",
                params: &[ParamSchema {
                    name: "columns",
                    kind: "array",
                    required: false,
                    description: "Column paths to export, in order (default the shown columns; any of `available`).",
                }],
                result: "{ tsv, rows }",
                mutating: false,
                permission: Permission::Read,
            },
            export_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.bulk_edit_import",
                tool: "bulk_edit_import",
                description: "Import edited text of editor.bulk_edit_export into the open grid. Rows are matched by key and columns by header, in any order. The cells that fit are written as one undo step; blank cells are skipped (a string field becomes empty), and unknown rows or bad values fail alone. The counts add up to `cells`.",
                params: &[ParamSchema {
                    name: "tsv",
                    kind: "string",
                    required: true,
                    description: "The edited text, header line included.",
                }],
                result: "{ cells, applied, unchanged, skipped, failed, undo_depth, changes: [{ line, row, column, before, after }], problems: [{ line, row, column, outcome, code, message, cells }], changes_omitted, problems_omitted } (each list holds at most 200)",
                mutating: true,
                permission: Permission::EditScene,
            },
            import_method as Handler,
        ),
    ]
}

/// The Export and Import buttons of the panel's toolbar. Both act on the whole grid through a
/// file, where Copy and Ctrl+V act on the selected range through the clipboard.
pub(super) fn draw_buttons(ui: &mut egui::Ui, world: &mut World, panel: &mut BulkEdit, grid: &mut Grid) {
    if ui
        .button(tr!("ed-bulk-edit-panel-export", "Export…"))
        .on_hover_text(tr!(
            "ed-bulk-edit-panel-write-the-shown-rows-and",
            "Write the shown rows and columns to a tab-separated file to edit in a spreadsheet"
        ))
        .clicked()
        && let Some(path) = crate::file_dialog::FileDialog::new()
            .set_file_name("bulk-edit.tsv")
            .add_filter("TSV", &["tsv", "txt"])
            .save_file()
    {
        panel.status = match export_file(world, grid, &path) {
            Ok(rows) => format!("Exported {rows} rows to {}", path.display()),
            Err(e) => e.message,
        };
    }
    if ui
        .button(tr!("ed-bulk-edit-panel-import", "Import…"))
        .on_hover_text(tr!(
            "ed-bulk-edit-panel-read-an-edited-export-back",
            "Read an edited export back into its rows (one undo step)"
        ))
        .clicked()
        && let Some(path) = crate::file_dialog::FileDialog::new()
            .add_filter("TSV", &["tsv", "txt"])
            .pick_file()
    {
        show_import(panel, import_file(world, grid, &path));
    }
}

/// Puts the outcome of an import into the panel: the counts as its status, the cells that were
/// not written as the list under it.
pub(super) fn show_import(panel: &mut BulkEdit, result: Result<ImportReport, PanelError>) {
    match result {
        Ok(report) => {
            panel.status = format!(
                "Imported {} cells: {} applied, {} unchanged, {} skipped, {} failed",
                report.cells, report.applied, report.unchanged, report.skipped, report.failed
            );
            panel.import_problems = report.problems;
        }
        Err(e) => {
            panel.status = e.message;
            panel.import_problems.clear();
        }
    }
}

/// The cells the last import skipped or refused, one line each.
pub(super) fn draw_problems(ui: &mut egui::Ui, panel: &mut BulkEdit) {
    if panel.import_problems.is_empty() {
        return;
    }
    let mut dismissed = false;
    ui.horizontal(|ui| {
        ui.label(tr!(
            "ed-bulk-edit-panel-not-imported",
            "Not imported: { $len }",
            len = panel.import_problems.len()
        ));
        dismissed = ui.button(tr!("ed-bulk-edit-panel-dismiss", "Dismiss")).clicked();
    });
    let height = ui.text_style_height(&egui::TextStyle::Body);
    egui::ScrollArea::vertical()
        .id_salt("bulk_edit_import_problems")
        .max_height(height * 6.0)
        .auto_shrink([false, true])
        .show_rows(ui, height, panel.import_problems.len(), |ui, rows| {
            for problem in &panel.import_problems[rows] {
                ui.label(problem_line(problem));
            }
        });
    if dismissed {
        panel.import_problems.clear();
    }
}

fn problem_line(problem: &ImportProblem) -> String {
    let column = problem
        .column
        .as_ref()
        .map(|column| format!(", {column}"))
        .unwrap_or_default();
    format!(
        "Line {}{column} ({}): {}",
        problem.line,
        problem.outcome.as_str(),
        problem.message
    )
}

#[cfg(test)]
mod tests;
