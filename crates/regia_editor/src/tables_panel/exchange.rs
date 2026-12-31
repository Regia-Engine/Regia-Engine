// SPDX-License-Identifier: MPL-2.0
//! Import and export of the Tables panel (`book/agents/editor-data-panels.md`, parity row P-282): a data
//! table or a curve table as CSV or JSON, and a data table as canonical `.table.ron`, with the same
//! library calls as `regia table to-csv|to-ron|to-json|from-json`.
//!
//! - **Export** writes the open table of the shown tab to a file, atomically. A data table goes out as CSV
//!   (`regia table to-csv`), JSON (an array of row objects keyed by `key`, `regia table to-json`) or the
//!   canonical `.table.ron` (`regia table to-ron`); a curve table as CSV or JSON in the layout of its CSV
//!   form (a curve per row, an x per column). Exporting never marks the table saved.
//! - **Import** replaces the open table with the file's rows, as one undo step. A data table keeps its row
//!   type and its text columns (the cell rules of `regia table to-ron --into`); an import that would add a
//!   schema error is refused and changes nothing. A curve table is replaced through the same operation as
//!   the CSV paste box.
//!
//! - **Re-import** reads the file the open table was last imported from again, with the same format and
//!   the same rules as Import. The panel remembers that file per table in `.regia/table-sources.ron`
//!   (editor state, not a content format), so a table closed and opened again, and an editor started
//!   again on the same project, keep it. The link is not a table edit and stays off the undo history.
//!   The panel compares a BLAKE3 digest of the bytes read at import with the file's bytes now (at most
//!   once a second while drawn) and offers the re-import when they differ. A same-size edit is a change.
//!   Identical bytes with a new modification time are not. Renaming the file reports it missing until
//!   Import binds the new path.
//!
//! A chooser has no tabular form and refuses all three.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::data::SchemaLookup;
use super::{PREFIX, TablesPanel, TablesTab, err, tab_param, with_panel, with_panel_lookup};
use crate::data_panels::{PanelError, str_param, write_atomic};
use crate::viewport_agent::Handler;

/// The file form of an import or export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExchangeFormat {
    /// RFC 4180 CSV (`.csv`).
    #[default]
    Csv,
    /// A JSON array of row objects keyed by `key` (`.json`).
    Json,
    /// The canonical `.table.ron` (data tables only).
    Ron,
}

impl ExchangeFormat {
    /// Every format, in menu order.
    pub const ALL: [ExchangeFormat; 3] = [Self::Csv, Self::Json, Self::Ron];

    /// `csv`, `json` or `ron`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Csv => "csv",   // l10n: verbatim
            Self::Json => "json", // l10n: verbatim
            Self::Ron => "ron",   // l10n: verbatim
        }
    }

    /// The format named `name`.
    ///
    /// # Errors
    ///
    /// `tables_panel_bad_format` for an unknown name.
    pub fn parse(name: &str) -> Result<Self, PanelError> {
        Self::ALL
            .into_iter()
            .find(|f| f.name() == name)
            .ok_or_else(|| err("bad_format", format!("unknown format `{name}` (csv, json, ron)")))
    }

    /// The format a file name suggests (`.csv`, `.json`, `.ron`), or `None`.
    #[must_use]
    pub fn of_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            "ron" => Some(Self::Ron),
            _ => None,
        }
    }
}

/// What an import or export did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExchangeOutcome {
    /// The tab whose table was read or written.
    pub tab: TablesTab,
    /// The file form.
    pub format: ExchangeFormat,
    /// The file.
    pub file: PathBuf,
    /// Rows written (data table) or curves written (curve table); for an import, the rows read.
    pub rows: usize,
    /// Whether this was an import.
    pub imported: bool,
}

/// BLAKE3 of the bytes read at import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    digest: [u8; 32],
}

impl FileStamp {
    fn of_bytes(bytes: &[u8]) -> Self {
        Self {
            digest: *blake3::hash(bytes).as_bytes(),
        }
    }

    fn of_file(file: &Path) -> Option<Self> {
        std::fs::read(file).ok().map(|bytes| Self::of_bytes(&bytes))
    }
}

/// What a check of a table's source file found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceState {
    /// The file's bytes differ from the import's (or the file is gone).
    pub changed: bool,
    /// The file no longer exists or cannot be read.
    pub missing: bool,
}

/// The file a table was last imported from: editor session state, not a table edit.
#[derive(Clone, Debug, PartialEq)]
pub struct TableSource {
    /// The file.
    pub file: PathBuf,
    /// The form it was read as.
    pub format: ExchangeFormat,
    stamp: Option<FileStamp>,
    /// The drawn panel's last check: the `egui` time and what it found.
    polled: Option<(f64, SourceState)>,
}

/// Seconds between the drawn panel's checks of the source file.
const POLL_SECONDS: f64 = 1.0;

impl TableSource {
    /// Compares the file's bytes with the digest of the bytes read at import.
    #[must_use]
    pub fn check(&self) -> SourceState {
        let _span = tracing::trace_span!(target: "regia_editor", "table_source_check").entered();
        let now = FileStamp::of_file(&self.file);
        SourceState {
            changed: now.as_ref().map(|s| s.digest) != self.stamp.as_ref().map(|s| s.digest),
            missing: now.is_none(),
        }
    }

    /// [`Self::check`], at most once per [`POLL_SECONDS`] of `time`.
    fn poll(&mut self, time: f64) -> SourceState {
        match self.polled {
            Some((at, state)) if time >= at && time - at < POLL_SECONDS => state,
            _ => {
                let state = self.check();
                self.polled = Some((time, state));
                state
            }
        }
    }

    fn json(&self) -> Value {
        let state = self.check();
        json!({
            "file": self.file.display().to_string(),
            "format": self.format.name(),
            "changed": state.changed,
            "missing": state.missing,
        })
    }
}

/// Editor-state sidecar (`.regia/table-sources.ron`). Not a content format.
const SOURCE_SIDECAR_VERSION: u32 = 1;

/// One persisted import binding. Paths under the project are stored relative to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredSource {
    file: String,
    format: String,
    digest: String,
}

#[derive(Serialize, Deserialize)]
struct SourceSidecar {
    format_version: u32,
    sources: BTreeMap<String, StoredSource>,
}

fn digest_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn parse_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = [0u8; 32];
    for (index, pair) in bytes.chunks(2).enumerate() {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out[index] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn stored_file(project: Option<&Path>, file: &Path) -> String {
    let Some(project) = project else {
        return file.to_string_lossy().into_owned();
    };
    match file.strip_prefix(project) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        _ => file.to_string_lossy().into_owned(),
    }
}

fn resolve_stored_file(project: &Path, stored: &str) -> Option<PathBuf> {
    if stored.is_empty() {
        return None;
    }
    let path = Path::new(stored);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(project.join(path))
}

fn sidecar_path(project: &Path) -> PathBuf {
    project.join(".regia").join("table-sources.ron")
}

/// The bindings a later editor start should load, keyed by asset path.
pub(super) fn source_binding_snapshot(
    panel: &TablesPanel,
    project: Option<&Path>,
) -> BTreeMap<String, StoredSource> {
    panel
        .sources
        .iter()
        .filter_map(|(asset, source)| {
            let digest = source.stamp.map(|stamp| digest_hex(&stamp.digest))?;
            Some((
                asset.clone(),
                StoredSource {
                    file: stored_file(project, &source.file),
                    format: source.format.name().to_owned(),
                    digest,
                },
            ))
        })
        .collect()
}

/// Writes `.regia/table-sources.ron` when the caller has seen the bindings change.
pub(super) fn persist_sources(panel: &TablesPanel, project: &Path) -> Result<(), PanelError> {
    let sidecar = SourceSidecar {
        format_version: SOURCE_SIDECAR_VERSION,
        sources: source_binding_snapshot(panel, Some(project)),
    };
    let text =
        ron::to_string(&sidecar).map_err(|error| err("io_failed", format!("table sources: {error}")))?;
    write_atomic(&sidecar_path(project), &text, PREFIX)
}

/// Fills `panel.sources` from `.regia/table-sources.ron` when that file is this version.
/// A missing, unreadable or other-version file leaves the panel empty. The stored digest is
/// kept; the file is not re-read to stamp it.
pub(super) fn restore_sources(panel: &mut TablesPanel, project: &Path) {
    let Ok(text) = std::fs::read_to_string(sidecar_path(project)) else {
        return;
    };
    let Ok(sidecar) = ron::from_str::<SourceSidecar>(&text) else {
        tracing::warn!(
            target: "regia_editor",
            "table source sidecar was not read: it is not the expected record"
        );
        return;
    };
    if sidecar.format_version != SOURCE_SIDECAR_VERSION {
        tracing::warn!(
            target: "regia_editor",
            version = sidecar.format_version,
            "table source sidecar version is not {SOURCE_SIDECAR_VERSION}; bindings were not loaded"
        );
        return;
    }
    for (asset, record) in sidecar.sources {
        let Some(source) = record.into_source(project) else {
            tracing::warn!(
                target: "regia_editor",
                %asset,
                "table source sidecar skipped a binding that does not decode"
            );
            continue;
        };
        panel.sources.insert(asset, source);
    }
}

impl StoredSource {
    fn into_source(self, project: &Path) -> Option<TableSource> {
        let format = ExchangeFormat::parse(&self.format).ok()?;
        let digest = parse_digest(&self.digest)?;
        let file = resolve_stored_file(project, &self.file)?;
        Some(TableSource {
            file,
            format,
            stamp: Some(FileStamp { digest }),
            polled: None,
        })
    }
}

impl TablesPanel {
    /// The asset path of the open table of `tab`.
    fn exchange_table_path(&self, tab: TablesTab) -> Result<&str, PanelError> {
        match tab {
            TablesTab::Data => self
                .data
                .as_ref()
                .map(|d| d.path.as_str())
                .ok_or_else(|| err("no_table", "open a data table first")),
            TablesTab::Curves => self
                .curves
                .as_ref()
                .map(|d| d.path.as_str())
                .ok_or_else(|| err("no_table", "open a curve table first")),
            TablesTab::Chooser => Err(err("not_exchangeable", "a chooser has no CSV or JSON form")),
        }
    }

    /// The file the open table of `tab` was last imported from, including a link restored from
    /// `.regia/table-sources.ron`.
    #[must_use]
    pub fn table_source(&self, tab: TablesTab) -> Option<&TableSource> {
        self.exchange_table_path(tab)
            .ok()
            .and_then(|path| self.sources.get(path))
    }

    /// The `source` object of the open table at `path` in the panel's state: `{ file, format, changed,
    /// missing }`, or `null` when it was not imported from a file.
    pub(super) fn source_json(&self, path: &str) -> Value {
        self.sources.get(path).map_or(Value::Null, TableSource::json)
    }

    fn exchange_format(format: Option<ExchangeFormat>, file: &Path) -> Result<ExchangeFormat, PanelError> {
        format.or_else(|| ExchangeFormat::of_path(file)).ok_or_else(|| {
            err(
                "bad_format",
                format!(
                    "{}: name a format (csv, json, ron) or use a .csv, .json or .ron file",
                    file.display()
                ),
            )
        })
    }

    /// Writes the table of `tab` (the shown tab by default) to `file` as `format` (default: from the file's
    /// extension), atomically.
    ///
    /// # Errors
    ///
    /// `tables_panel_no_table`, `tables_panel_not_exchangeable` (a chooser, or a curve table as `ron`),
    /// `tables_panel_bad_format`, `tables_panel_io_failed`, or a writer's code.
    pub fn export_table(
        &mut self,
        tab: Option<TablesTab>,
        format: Option<ExchangeFormat>,
        file: &Path,
    ) -> Result<ExchangeOutcome, PanelError> {
        let tab = tab.unwrap_or(self.tab);
        let format = Self::exchange_format(format, file)?;
        let (text, rows) = match tab {
            TablesTab::Data => {
                let doc = self
                    .data
                    .as_ref()
                    .ok_or_else(|| err("no_table", "open a data table first"))?;
                (doc.export_text(format)?, doc.raw.rows.len())
            }
            TablesTab::Curves => {
                let doc = self.curve_doc()?;
                let csv = doc
                    .table
                    .to_csv_string()
                    .map_err(|e| PanelError::new(e.code(), e.to_string()))?;
                let text = match format {
                    ExchangeFormat::Csv => csv,
                    ExchangeFormat::Json => regia_asset_pipeline::table_json::csv_to_json(&csv)
                        .map_err(|issue| PanelError::new(issue.code.code(), issue.to_string()))?,
                    ExchangeFormat::Ron => {
                        return Err(err(
                            "not_exchangeable",
                            "a curve table exports as csv or json; Save writes its .curves.ron",
                        ));
                    }
                };
                (text, doc.table.curves().len())
            }
            TablesTab::Chooser => {
                return Err(err("not_exchangeable", "a chooser has no CSV or JSON form"));
            }
        };
        write_atomic(file, &text, PREFIX)?;
        Ok(ExchangeOutcome {
            tab,
            format,
            file: file.to_path_buf(),
            rows,
            imported: false,
        })
    }

    /// Replaces the table of `tab` (the shown tab by default) with the rows of `file`, as `format` (default:
    /// from the file's extension), as one undo step; the table is then unsaved.
    ///
    /// # Errors
    ///
    /// `tables_panel_no_table`, `tables_panel_not_exchangeable`, `tables_panel_bad_format`,
    /// `tables_panel_file_not_found`, the reader's `table_*` or `curve_*` code, or the first schema error an
    /// import would add (nothing is changed then).
    pub(super) fn import_table(
        &mut self,
        tab: Option<TablesTab>,
        format: Option<ExchangeFormat>,
        file: &Path,
        lookup: &SchemaLookup<'_>,
    ) -> Result<ExchangeOutcome, PanelError> {
        let tab = tab.unwrap_or(self.tab);
        let format = Self::exchange_format(format, file)?;
        // The digest is of the bytes this import read. A write after the read is a change next check.
        let text = std::fs::read_to_string(file)
            .map_err(|e| err("file_not_found", format!("{}: {e}", file.display())))?;
        let stamp = Some(FileStamp::of_bytes(text.as_bytes()));
        let rows = match tab {
            TablesTab::Data => {
                let doc = self
                    .data
                    .as_mut()
                    .ok_or_else(|| err("no_table", "open a data table first"))?;
                doc.import_text(&text, format, lookup)?
            }
            TablesTab::Curves => {
                let csv = match format {
                    ExchangeFormat::Csv => text,
                    ExchangeFormat::Json => {
                        regia_asset_pipeline::table_json::json_to_csv_keyed(&text, "name")
                            .map_err(|issue| PanelError::new(issue.code.code(), issue.to_string()))?
                    }
                    ExchangeFormat::Ron => {
                        return Err(err(
                            "not_exchangeable",
                            "a curve table imports from csv or json; open the .curves.ron to edit it",
                        ));
                    }
                };
                self.curve_edit(&json!({ "op": "import_csv", "csv": csv }))?;
                self.curve_doc()?.table.curves().len()
            }
            TablesTab::Chooser => {
                return Err(err("not_exchangeable", "a chooser has no CSV or JSON form"));
            }
        };
        let path = self.exchange_table_path(tab)?.to_owned();
        self.sources.insert(
            path,
            TableSource {
                file: file.to_path_buf(),
                format,
                stamp,
                polled: None,
            },
        );
        Ok(ExchangeOutcome {
            tab,
            format,
            file: file.to_path_buf(),
            rows,
            imported: true,
        })
    }

    /// Imports the open table of `tab` (the shown tab by default) again from the file it was last imported
    /// from, as that format: [`Self::import_table`]'s one undo step and rules. A refused re-import changes
    /// nothing and keeps the source.
    ///
    /// # Errors
    ///
    /// `tables_panel_no_source` for a table not imported from a file, or an error of
    /// [`Self::import_table`].
    pub(super) fn reimport_table(
        &mut self,
        tab: Option<TablesTab>,
        lookup: &SchemaLookup<'_>,
    ) -> Result<ExchangeOutcome, PanelError> {
        let tab = tab.unwrap_or(self.tab);
        let path = self.exchange_table_path(tab)?;
        let source = self.sources.get(path).cloned().ok_or_else(|| {
            err(
                "no_source",
                format!("{path} was not imported from a file; use Import… first"),
            )
        })?;
        self.import_table(Some(tab), Some(source.format), &source.file, lookup)
    }
}

/// The Import and Export row of the panel: a format picker, a file field with a picker, and the buttons.
/// Returns the outcome or the error of the button clicked.
pub(super) fn draw_exchange(
    ui: &mut egui::Ui,
    panel: &mut TablesPanel,
    project: Option<&Path>,
    lookup: &SchemaLookup<'_>,
) -> Option<Result<ExchangeOutcome, PanelError>> {
    if panel.tab == TablesTab::Chooser {
        return None;
    }
    let open = match panel.tab {
        TablesTab::Data => panel.data.is_some(),
        TablesTab::Curves => panel.curves.is_some(),
        TablesTab::Chooser => false,
    };
    let mut result = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-tables-panel-exchange", "Exchange"));
        egui::ComboBox::from_id_salt("tables_exchange_format")
            .selected_text(panel.exchange_format.name())
            .show_ui(ui, |ui| {
                for f in ExchangeFormat::ALL {
                    if f == ExchangeFormat::Ron && panel.tab != TablesTab::Data {
                        continue;
                    }
                    ui.selectable_value(&mut panel.exchange_format, f, f.name());
                }
            })
            .response
            .on_hover_text(tr!(
                "ed-tables-panel-the-file-form-of-import",
                "The file form of Import and Export"
            ));
        ui.add(
            crate::controls::floor_singleline(ui, &mut panel.exchange_path)
                .hint_text(tr!(
                    "ed-tables-panel-file-to-import-or-export",
                    "file to import or export"
                ))
                .desired_width(200.0),
        );
        if ui
            .button("…")
            .on_hover_text(tr!(
                "ed-tables-panel-pick-the-file-to-import",
                "Pick the file to import or export"
            ))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("CSV / JSON / RON", &["csv", "json", "ron"])
                .pick_file()
        {
            panel.exchange_path = path.display().to_string();
            if let Some(f) = ExchangeFormat::of_path(&path)
                && (f != ExchangeFormat::Ron || panel.tab == TablesTab::Data)
            {
                panel.exchange_format = f;
            }
        }
        let file = {
            let text = panel.exchange_path.trim();
            (!text.is_empty()).then(|| {
                let path = PathBuf::from(text);
                match project {
                    Some(project) if path.is_relative() => project.join("assets").join(path),
                    _ => path,
                }
            })
        };
        let format = Some(panel.exchange_format);
        let import = ui
            .add_enabled(
                open && file.is_some(),
                egui::Button::new(tr!("ed-tables-panel-import", "Import…")),
            )
            .on_hover_text(tr!(
                "ed-tables-panel-replace-the-open-table-with",
                "Replace the open table with the rows of the file (one undo step)"
            ));
        let export = ui
            .add_enabled(
                open && file.is_some(),
                egui::Button::new(tr!("ed-tables-panel-export", "Export…")),
            )
            .on_hover_text(tr!(
                "ed-tables-panel-write-the-open-table-to",
                "Write the open table to the file (regia table to-csv, to-json, to-ron)"
            ));
        #[cfg(test)]
        ui.data_mut(|d| {
            d.insert_temp(egui::Id::new("tables-exchange-test-import"), import.id);
            d.insert_temp(egui::Id::new("tables-exchange-test-export"), export.id);
        });
        if let Some(file) = &file {
            if import.clicked() {
                result = Some(panel.import_table(None, format, file, lookup));
            }
            if export.clicked() {
                result = Some(panel.export_table(None, format, file));
            }
        }
    });
    if open && let Some(reimport) = draw_source(ui, panel, project, lookup) {
        result = Some(reimport);
    }
    if let Some(Ok(outcome)) = &result {
        panel.last_exchange = Some(outcome.clone());
    }
    if let Some(done) = &panel.last_exchange {
        ui.weak(tr!(
            "ed-tables-panel-row-s",
            "{ $n } { $rows ->\n    [one] { $rows } row\n   *[other] { $rows } rows\n} { $n2 } { $display }",
            n = if done.imported { "imported" } else { "exported" },
            rows = done.rows,
            n2 = if done.imported { "from" } else { "to" },
            display = done.file.display()
        ));
    }
    result
}

/// The source row of the open table: the file it was imported from, a notice when the file changed or is
/// gone, and **Re-import**. Returns the re-import's outcome or error when the button was used.
fn draw_source(
    ui: &mut egui::Ui,
    panel: &mut TablesPanel,
    project: Option<&Path>,
    lookup: &SchemaLookup<'_>,
) -> Option<Result<ExchangeOutcome, PanelError>> {
    let path = panel.exchange_table_path(panel.tab).ok()?.to_owned();
    let time = ui.input(|i| i.time);
    let source = panel.sources.get_mut(&path)?;
    let state = source.poll(time);
    let assets = project.map(|p| p.join("assets"));
    let shown = assets
        .as_deref()
        .and_then(|assets| source.file.strip_prefix(assets).ok())
        .unwrap_or(&source.file)
        .display()
        .to_string();
    let mut clicked = false;
    ui.horizontal_wrapped(|ui| {
        ui.weak(tr!(
            "ed-tables-panel-source-file",
            "Source: { $file }",
            file = shown
        ));
        let warn = ui.visuals().warn_fg_color;
        if state.missing {
            ui.colored_label(
                warn,
                tr!("ed-tables-panel-source-missing", "The source file is missing"),
            );
        } else if state.changed {
            ui.colored_label(
                warn,
                tr!(
                    "ed-tables-panel-source-changed",
                    "The source file changed since it was imported"
                ),
            );
        }
        let button = ui
            .add_enabled(
                !state.missing,
                egui::Button::new(tr!("ed-tables-panel-reimport", "Re-import")),
            )
            .on_hover_text(tr!(
                "ed-tables-panel-reimport-hover",
                "Replace the open table with the rows of its source file again (one undo step)"
            ));
        #[cfg(test)]
        ui.data_mut(|d| {
            d.insert_temp(egui::Id::new("tables-exchange-test-reimport"), button.id);
            d.insert_temp(
                egui::Id::new("tables-exchange-test-source-changed"),
                state.changed,
            );
        });
        clicked = button.clicked();
    });
    clicked.then(|| panel.reimport_table(None, lookup))
}

// --------------------------------------------------------------------------------------- agent surface

fn outcome_json(world: &World, outcome: &ExchangeOutcome) -> Value {
    let undo_depth = world
        .get_resource::<TablesPanel>()
        .map_or(0, |p| match outcome.tab {
            TablesTab::Data => p.data.as_ref().map_or(0, |d| d.undo_depth()),
            TablesTab::Curves => p.curves.as_ref().map_or(0, |d| d.undo.len()),
            TablesTab::Chooser => 0,
        });
    json!({
        "tab": outcome.tab.name(),
        "format": outcome.format.name(),
        "file": outcome.file.display().to_string(),
        "rows": outcome.rows,
        "imported": outcome.imported,
        "undo_depth": undo_depth,
    })
}

fn format_param(params: &Value) -> Result<Option<ExchangeFormat>, RpcError> {
    match params.get("format") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => ExchangeFormat::parse(name)
            .map(Some)
            .map_err(|e| e.rpc(super::HINT)),
        Some(_) => Err(RpcError::invalid_params("`format` must be a string")),
    }
}

/// A request path under the project's `assets/` (an `assets/` prefix is dropped), like every other
/// `editor.tables_panel_*` path.
fn request_file(world: &World, text: &str) -> Result<PathBuf, RpcError> {
    let root = crate::mesh_source::project_root(world)
        .ok_or_else(|| err("no_project", "open a project first").rpc(super::HINT))?;
    crate::agent_ext::assets_request_path(&root, "path", text)
}

/// `editor.tables_panel_import`.
fn panel_import(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tab = tab_param(params)?;
    let format = format_param(params)?;
    let text = str_param(params, "path")?.to_owned();
    let file = request_file(world, &text)?;
    let outcome = with_panel_lookup(world, |panel, _, lookup| {
        panel.import_table(tab, format, &file, lookup)
    })?;
    Ok(outcome_json(world, &outcome))
}

/// `editor.tables_panel_reimport`.
fn panel_reimport(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tab = tab_param(params)?;
    let outcome = with_panel_lookup(world, |panel, _, lookup| panel.reimport_table(tab, lookup))?;
    Ok(outcome_json(world, &outcome))
}

/// `editor.tables_panel_export`.
fn panel_export(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tab = tab_param(params)?;
    let format = format_param(params)?;
    let text = str_param(params, "path")?.to_owned();
    let file = request_file(world, &text)?;
    let outcome = with_panel(world, |panel, _| panel.export_table(tab, format, &file))?;
    Ok(outcome_json(world, &outcome))
}

const EXCHANGE_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "path",
        kind: "string",
        required: true,
        description: "The file under the project's assets/ (import: it must exist).",
    },
    ParamSchema {
        name: "format",
        kind: "string",
        required: false,
        description: "csv | json | ron (ron: data tables only); default from the file's extension.",
    },
    ParamSchema {
        name: "tab",
        kind: "string",
        required: false,
        description: "curves | data; default the shown tab.",
    },
];

const REIMPORT_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "tab",
    kind: "string",
    required: false,
    description: "curves | data; default the shown tab.",
}];

const RESULT: &str = "{ tab, format, file, rows, imported, undo_depth }";

/// The import and export methods (appended to [`super::methods`]).
pub(super) fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tables_panel_import",
                tool: "tables_panel_import",
                description: "Replace the open data table or curve table with the rows of a CSV or JSON file (a data \
                    table also from `.table.ron`), as one undo step; the table keeps its row type and text columns. An \
                    import that would add a schema error is refused and changes nothing. Save writes the table's own file.",
                params: EXCHANGE_PARAMS,
                result: RESULT,
                mutating: true,
                permission: Permission::Assets,
            },
            panel_import as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tables_panel_reimport",
                tool: "tables_panel_reimport",
                description: "Import the open data table or curve table again from the file it was last imported from, \
                    as the same format, with the rules of `editor.tables_panel_import`: one undo \
                    step, the row type and text columns kept, a schema error refused with nothing changed. The binding \
                    is kept in `.regia/table-sources.ron` and loaded again when the editor opens the project. The panel's \
                    `source` shows the file and whether its bytes differ from the import digest; a table without one is \
                    `tables_panel_no_source`.",
                params: REIMPORT_PARAMS,
                result: RESULT,
                mutating: true,
                permission: Permission::Assets,
            },
            panel_reimport as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tables_panel_export",
                tool: "tables_panel_export",
                description: "Write the open data table or curve table to a CSV or JSON file (a data table also as \
                    canonical `.table.ron`), atomically, with the same library call as `regia table to-csv`, `to-json` \
                    and `to-ron`. The table is not marked saved.",
                params: EXCHANGE_PARAMS,
                result: RESULT,
                mutating: true,
                permission: Permission::Assets,
            },
            panel_export as Handler,
        ),
    ]
}
