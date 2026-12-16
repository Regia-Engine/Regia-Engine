// SPDX-License-Identifier: MPL-2.0
//! CSV export for the Profiler panel (ADR-15116).
//!
//! Each table writes RFC 4180 text (header row, CRLF, `.` decimals, UTF-8) through
//! `regia_telemetry::csv_table`. A table larger than one million rows reports a size estimate
//! and waits for `confirm` before writing. Export is a file write, not a document edit, so it
//! stays off the undo stack.

use regia::telemetry::csv_table::{self, FrameHistoryRow, GpuMemoryCsvRow, MonitorCsvRow};
use regia::telemetry::profile_capture::TimelineStrip;
use regia::telemetry::range_analysis::{self, RangeTableOptions};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::agent_parity::{self, EditorAction, action_button};
use crate::profiler_model::FrameSample;
use crate::profiler_range::ProfilerRangeState;
use crate::viewport_agent::Handler;

/// Bytes-per-row hint used only for the size estimate.
const HISTORY_BYTES: usize = 80;
const RANGE_BYTES: usize = 160;
const MONITOR_BYTES: usize = 64;
const TIMELINE_BYTES: usize = 96;
const GPU_BYTES: usize = 120;

/// A CSV request on an editor profiler read.
#[derive(Clone, Debug)]
pub(crate) struct CsvWant {
    /// Project-relative `.csv` path, when the caller named one.
    path: Option<String>,
    /// The caller accepted an export larger than the confirm threshold.
    confirm: bool,
}

/// Status of the History, Monitors, and GPU export buttons.
///
/// The Timeline tab keeps its own flags on [`ProfilerRangeState`] so a UI test without a world
/// can see them. One resource is enough here: the panel draws one of these tabs per frame.
#[derive(Resource, Clone, Debug, Default)]
pub struct ProfilerCsvUi {
    /// Last status sentence for `table`.
    pub status: String,
    /// Table the status belongs to.
    pub table: String,
    /// Table waiting for Export anyway.
    pub pending: Option<String>,
    /// Rows in the pending export.
    pub pending_rows: u64,
    /// Estimated file size of the pending export, bytes.
    pub pending_bytes: u64,
}

/// `Some` when `format` is `csv`. Absent keeps the JSON answer. Anything else is
/// `profiler_bad_format`.
pub(crate) fn csv_want(params: &Value) -> Result<Option<CsvWant>, RpcError> {
    let format = opt_str(params, "format")?;
    match csv_table::require_csv_format(format) {
        Ok(false) => Ok(None),
        Ok(true) => Ok(Some(parse_want(params)?)),
        Err(_) => Err(refused("profiler_bad_format", "`format` must be csv")),
    }
}

/// Pure inline CSV switch for read-only editor queries (`editor.gpu_resources`). Never reads
/// `path` or `confirm` and never writes files (ADR-15790).
pub(crate) fn csv_inline_want(params: &Value) -> Result<bool, RpcError> {
    let format = opt_str(params, "format")?;
    match csv_table::require_csv_format(format) {
        Ok(want) => Ok(want),
        Err(_) => Err(refused("profiler_bad_format", "`format` must be csv")),
    }
}

/// Adds inline `csv` and row count to a read-only editor answer without touching the filesystem.
pub(crate) fn attach_inline_csv(mut answer: Value, rows: usize, csv_text: String) -> Value {
    if let Some(obj) = answer.as_object_mut() {
        if obj.get("rows").is_none() {
            obj.insert("rows".into(), json!(rows));
        } else {
            obj.insert("csv_rows".into(), json!(rows));
        }
        obj.insert("csv".into(), Value::String(csv_text));
    }
    answer
}

/// `editor.profiler_export`: omitted `format` means CSV. `json` and any other value are
/// `profiler_bad_format`.
fn csv_want_default(params: &Value) -> Result<CsvWant, RpcError> {
    match opt_str(params, "format")? {
        None | Some("") => parse_want(params),
        Some(value) if value.eq_ignore_ascii_case("csv") => parse_want(params),
        Some(_) => Err(refused("profiler_bad_format", "`format` must be csv")),
    }
}

fn parse_want(params: &Value) -> Result<CsvWant, RpcError> {
    Ok(CsvWant {
        path: opt_str(params, "path")?.map(str::to_owned),
        confirm: opt_bool(params, "confirm")?.unwrap_or(false),
    })
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(refused(
            if key == "path" {
                "profiler_bad_path"
            } else {
                "profiler_bad_format"
            },
            format!("`{key}` must be a string"),
        )),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(refused("profiler_bad_flag", format!("`{key}` must be a boolean"))),
    }
}

fn refused(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/profiler.md")
}

fn error_code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn as_u64(rows: usize) -> u64 {
    u64::try_from(rows).unwrap_or(u64::MAX)
}

fn default_rel(table: &str) -> String {
    format!("captures/profiler/{table}.csv")
}

fn write_under(world: &World, rel: &str, text: &str) -> Result<(), RpcError> {
    let relative = regia_core::project_path::check_relative(rel).map_err(|_| {
        refused(
            "profiler_bad_path",
            "`path` must be project-relative, without `..`, and end in .csv",
        )
    })?;
    if !rel.to_ascii_lowercase().ends_with(".csv") {
        return Err(refused(
            "profiler_bad_path",
            "`path` must be project-relative, without `..`, and end in .csv",
        ));
    }
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .ok_or_else(|| refused("profiler_no_project", "Open a project before exporting CSV."))?;
    let file = root.join(relative);
    csv_table::write_csv_file(&file, text).map_err(|err| refused("profiler_write_failed", err.to_string()))
}

fn fail_text(err: &RpcError) -> String {
    if error_code(err) == "profiler_no_project" {
        tr!(
            "ed-profiler-csv-no-project",
            "Open a project before exporting CSV."
        )
    } else {
        tr!(
            "ed-profiler-csv-failed",
            "Export failed: { $message }",
            message = err.message.as_str()
        )
    }
}

fn wrote_text(path: &str) -> String {
    tr!("ed-profiler-csv-wrote", "Wrote { $path }", path = path)
}

/// Hover text for an Export CSV button. The key lives in this module so every table can share it.
#[must_use]
pub(crate) fn table_hover() -> String {
    tr!("ed-profiler-csv-hover", "Export this table as CSV")
}

/// Hover text for the Timeline span export.
#[must_use]
pub(crate) fn spans_hover() -> String {
    tr!(
        "ed-profiler-csv-spans-hover",
        "Export timeline spans in the selected range as CSV"
    )
}

/// The size-confirmation sentence. `bytes` is the estimate; the label shows kibibytes.
#[must_use]
pub(crate) fn estimate_text(rows: u64, bytes: u64) -> String {
    tr!(
        "ed-profiler-csv-estimate",
        "{ $rows } rows, about { $kib } KiB. Export this file?",
        rows = rows,
        kib = bytes / 1024
    )
}

/// Adds `csv`, `path`, and the row count to `answer`.
///
/// An existing `rows` array is left in place and the count is stored as `csv_rows`. A table over
/// the confirm threshold omits the body until `confirm` is set, and then writes the file without
/// inlining the text. A missing project is ignored when the caller did not name a path and the
/// body is small enough to return inline.
pub(crate) fn attach_csv(
    world: &World,
    mut answer: Value,
    table: &str,
    rows: usize,
    csv_text: String,
    want: CsvWant,
    bytes_per_row: usize,
) -> Result<Value, RpcError> {
    let Some(obj) = answer.as_object_mut() else {
        return Ok(answer);
    };
    if obj.get("rows").is_none() {
        obj.insert("rows".into(), json!(rows));
    } else {
        obj.insert("csv_rows".into(), json!(rows));
    }
    let huge = csv_table::needs_size_confirm(rows);
    if huge && !want.confirm {
        obj.insert("confirm_required".into(), json!(true));
        obj.insert(
            "estimate_bytes".into(),
            json!(csv_table::estimate_bytes(rows, bytes_per_row)),
        );
        return Ok(answer);
    }
    if !huge {
        obj.insert("csv".into(), Value::String(csv_text.clone()));
    }
    let rel = want.path.clone().unwrap_or_else(|| default_rel(table));
    match write_under(world, &rel, &csv_text) {
        Ok(()) => {
            obj.insert("path".into(), json!(rel));
        }
        Err(err) if want.path.is_none() && error_code(&err) == "profiler_no_project" && !huge => {}
        Err(err) => return Err(err),
    }
    Ok(answer)
}

fn deliver(
    world: &World,
    table: &str,
    rows: usize,
    want: CsvWant,
    bytes_per_row: usize,
    build: impl FnOnce() -> Result<String, RpcError>,
) -> Result<Value, RpcError> {
    if csv_table::needs_size_confirm(rows) && !want.confirm {
        return Ok(json!({
            "table": table,
            "rows": rows,
            "confirm_required": true,
            "estimate_bytes": csv_table::estimate_bytes(rows, bytes_per_row),
        }));
    }
    let text = build()?;
    attach_csv(
        world,
        json!({ "table": table }),
        table,
        rows,
        text,
        want,
        bytes_per_row,
    )
}

/// Frame-history rows in graph order, with the same hitch rule as the history graph.
#[must_use]
pub(crate) fn frame_history_rows(samples: &[FrameSample]) -> Vec<FrameHistoryRow> {
    let ms: Vec<f64> = samples.iter().map(|sample| sample.ms).collect();
    let threshold = csv_table::hitch_threshold_ms(&ms);
    samples
        .iter()
        .enumerate()
        .map(|(index, sample)| FrameHistoryRow {
            index: as_u64(index),
            ms: sample.ms,
            hitch: csv_table::frame_is_hitch(sample.ms, threshold),
            spans: sample.spans.clone(),
        })
        .collect()
}

/// Charted monitor rows as CSV records. A row with no summary leaves the statistic fields empty.
#[must_use]
pub(crate) fn monitor_csv_rows(rows: &[crate::profiler_modules::MonitorRow]) -> Vec<MonitorCsvRow> {
    rows.iter()
        .map(|row| {
            let summary = row.summary;
            MonitorCsvRow {
                counter: row.name.clone(),
                last: summary.map(|summary| summary.last),
                min: summary.map(|summary| summary.min),
                max: summary.map(|summary| summary.max),
                avg: summary.map(|summary| summary.avg),
            }
        })
        .collect()
}

/// GPU resource rows as CSV records, in the caller's order.
#[must_use]
pub(crate) fn gpu_memory_rows(rows: &[crate::gpu_browser::GpuRow]) -> Vec<GpuMemoryCsvRow> {
    rows.iter()
        .map(|row| {
            let (width, height, layers, mips) = match row.extent {
                Some((width, height, layers, mips)) => (
                    width.to_string(),
                    height.to_string(),
                    layers.to_string(),
                    mips.to_string(),
                ),
                None => (String::new(), String::new(), String::new(), String::new()),
            };
            GpuMemoryCsvRow {
                label: row.label.clone(),
                kind: row.kind.name().to_owned(),
                format: row.format.clone().unwrap_or_default(),
                usage: row.usage.clone().unwrap_or_default(),
                width,
                height,
                layers,
                mips,
                bytes: row.bytes,
                count: row.count,
                owner: row.owner.clone(),
                category: row.category.clone(),
            }
        })
        .collect()
}

fn count_visible_spans(
    strip: &TimelineStrip,
    range: Option<range_analysis::TimeRange>,
    threads: Option<&[String]>,
) -> usize {
    let mut count = 0;
    for thread in &strip.combined.threads {
        if let Some(allow) = threads
            && !allow.iter().any(|name| name == &thread.name)
        {
            continue;
        }
        for span in &thread.spans {
            if let Some(range) = range
                && !range_analysis::span_intersects_range(span, range)
            {
                continue;
            }
            count += 1;
        }
    }
    count
}

struct TimelinePlan {
    table: bool,
    spans: bool,
    confirmed: bool,
    options: RangeTableOptions,
    range: Option<range_analysis::TimeRange>,
    clipped: bool,
}

fn take_timeline_plan(world: &mut World) -> Option<TimelinePlan> {
    let mut state = world.get_resource_mut::<ProfilerRangeState>()?;
    if !state.export_table && !state.export_spans {
        return None;
    }
    let plan = TimelinePlan {
        table: state.export_table,
        spans: state.export_spans,
        confirmed: state.export_confirmed,
        options: state.table_options.clone(),
        range: state.selected_range,
        clipped: state.range_clipped,
    };
    state.export_table = false;
    state.export_spans = false;
    state.export_confirmed = false;
    Some(plan)
}

/// Writes the Timeline tab's pending CSV exports and clears the request flags.
///
/// The range table uses the current sort, filter, and selected range. Timeline spans use that
/// range and the visible thread list (`None` keeps every thread). A table over the confirm
/// threshold sets the estimate on the range state and does not write.
pub(crate) fn flush_timeline_export(world: &mut World, strip: &TimelineStrip) {
    let Some(plan) = take_timeline_plan(world) else {
        return;
    };
    let _span = tracing::info_span!("profiler_csv_export", table = "timeline").entered();
    let mut notes = Vec::new();
    let mut confirm: Option<(u64, u64, bool)> = None;
    if plan.table {
        let table = range_analysis::compute_range_table(strip, plan.range, plan.clipped, &plan.options);
        let count = table.rows.len();
        if csv_table::needs_size_confirm(count) && !plan.confirmed {
            confirm = Some((
                as_u64(count),
                csv_table::estimate_bytes(count, RANGE_BYTES),
                false,
            ));
        } else {
            match csv_table::range_rows_csv(&table.rows)
                .map_err(|err| refused("profiler_write_failed", err.to_string()))
                .and_then(|text| write_rel(world, "span_table", &text))
            {
                Ok(path) => notes.push(wrote_text(&path)),
                Err(err) => notes.push(fail_text(&err)),
            }
        }
    }
    if plan.spans {
        let threads = plan.options.threads.as_deref();
        let count = count_visible_spans(strip, plan.range, threads);
        if csv_table::needs_size_confirm(count) && !plan.confirmed {
            confirm = Some((
                as_u64(count),
                csv_table::estimate_bytes(count, TIMELINE_BYTES),
                true,
            ));
        } else {
            match csv_table::timeline_spans_csv(strip, plan.range, threads)
                .map_err(|err| refused("profiler_write_failed", err.to_string()))
                .and_then(|(text, _)| write_rel(world, "timeline_spans", &text))
            {
                Ok(path) => notes.push(wrote_text(&path)),
                Err(err) => notes.push(fail_text(&err)),
            }
        }
    }
    if let Some(mut state) = world.get_resource_mut::<ProfilerRangeState>() {
        state.export_status = notes.join(" ");
        if let Some((rows, bytes, spans)) = confirm {
            state.export_confirm_rows = Some(rows);
            state.export_confirm_bytes = bytes;
            state.export_confirm_spans = spans;
        } else {
            state.export_confirm_rows = None;
            state.export_confirm_bytes = 0;
            state.export_confirm_spans = false;
        }
    }
}

fn write_rel(world: &World, table: &str, text: &str) -> Result<String, RpcError> {
    let rel = default_rel(table);
    write_under(world, &rel, text)?;
    Ok(rel)
}

/// Ctrl+S / Cmd+S while the pointer is inside `panel` and no text field has focus.
///
/// The key stays available for Save when the pointer is elsewhere or a text field is focused.
#[must_use]
pub(crate) fn export_shortcut(ui: &mut egui::Ui, panel: egui::Rect) -> bool {
    if !ui.rect_contains_pointer(panel) || ui.ctx().text_edit_focused() {
        return false;
    }
    ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::S))
}

/// Draws Export CSV for one table and writes it when the button or Ctrl+S asks.
///
/// `build` runs only for that request. A table over the confirm threshold stores an estimate on
/// [`ProfilerCsvUi`] and waits for Export anyway.
pub(crate) fn ui_export(
    ui: &mut egui::Ui,
    world: &mut World,
    action: &EditorAction,
    table: &str,
    row_count: usize,
    bytes_per_row: usize,
    build: impl FnOnce() -> Result<String, csv_table::CsvError>,
) {
    let panel = ui.max_rect();
    let mut activate = false;
    let mut confirmed = false;
    ui.horizontal(|ui| {
        let hover = table_hover();
        let response = action_button(ui, action).on_hover_text(hover);
        activate = response.clicked() || export_shortcut(ui, panel);
        let pending = world
            .get_resource::<ProfilerCsvUi>()
            .and_then(|state| state.pending.clone());
        if pending.as_deref() == Some(table) {
            let (rows, bytes) = world
                .get_resource::<ProfilerCsvUi>()
                .map(|state| (state.pending_rows, state.pending_bytes))
                .unwrap_or((0, 0));
            ui.label(estimate_text(rows, bytes));
            let confirm =
                action_button(ui, &agent_parity::PROFILER_EXPORT_CONFIRM).on_hover_text(table_hover());
            confirmed = confirm.clicked();
        }
        let status = world
            .get_resource::<ProfilerCsvUi>()
            .filter(|state| state.table == table)
            .map(|state| state.status.clone())
            .unwrap_or_default();
        if !status.is_empty() {
            ui.label(status);
        }
    });
    if !activate && !confirmed {
        return;
    }
    let _span = tracing::info_span!("profiler_csv_export", table, rows = row_count).entered();
    if csv_table::needs_size_confirm(row_count) && !confirmed {
        let bytes = csv_table::estimate_bytes(row_count, bytes_per_row);
        let mut state = world.get_resource_or_insert_with(ProfilerCsvUi::default);
        state.pending = Some(table.to_owned());
        state.pending_rows = as_u64(row_count);
        state.pending_bytes = bytes;
        state.table = table.to_owned();
        state.status.clear();
        return;
    }
    let outcome = match build() {
        Ok(text) => match write_rel(world, table, &text) {
            Ok(path) => wrote_text(&path),
            Err(err) => fail_text(&err),
        },
        Err(err) => tr!(
            "ed-profiler-csv-failed",
            "Export failed: { $message }",
            message = err.to_string()
        ),
    };
    let mut state = world.get_resource_or_insert_with(ProfilerCsvUi::default);
    state.pending = None;
    state.pending_rows = 0;
    state.pending_bytes = 0;
    state.table = table.to_owned();
    state.status = outcome;
}

fn range_state(world: &World) -> (RangeTableOptions, Option<range_analysis::TimeRange>, bool) {
    world
        .get_resource::<ProfilerRangeState>()
        .map(|state| {
            (
                state.table_options.clone(),
                state.selected_range,
                state.range_clipped,
            )
        })
        .unwrap_or_else(|| (RangeTableOptions::default(), None, false))
}

fn editor_profiler_export(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let table = opt_str(params, "table")?.ok_or_else(|| {
        refused(
            "profiler_bad_table",
            "`table` must be frame_history, span_table, monitors, timeline_spans or gpu_memory",
        )
    })?;
    let want = csv_want_default(params)?;
    match table {
        "frame_history" => {
            let history = crate::profiler_source::read_source(world, u64::MAX, false, 1).history;
            let rows = frame_history_rows(&history);
            let count = rows.len();
            deliver(world, "frame_history", count, want, HISTORY_BYTES, || {
                csv_table::frame_history_csv(&rows)
                    .map_err(|err| refused("profiler_write_failed", err.to_string()))
            })
        }
        "span_table" => {
            let (strip, _) = crate::profiler_range::read_editor_strip(
                world,
                None,
                crate::profiler_source::MAX_TIMELINE_FRAMES,
            )?;
            let (options, range, clipped) = range_state(world);
            let table = range_analysis::compute_range_table(&strip, range, clipped, &options);
            let count = table.rows.len();
            deliver(world, "span_table", count, want, RANGE_BYTES, || {
                csv_table::range_rows_csv(&table.rows)
                    .map_err(|err| refused("profiler_write_failed", err.to_string()))
            })
        }
        "monitors" => {
            let listing = crate::profiler_modules::monitor_source(world);
            let rows = monitor_csv_rows(&listing.rows);
            let count = rows.len();
            deliver(world, "monitors", count, want, MONITOR_BYTES, || {
                csv_table::monitors_csv(&rows)
                    .map_err(|err| refused("profiler_write_failed", err.to_string()))
            })
        }
        "timeline_spans" => {
            let (strip, _) = crate::profiler_range::read_editor_strip(
                world,
                None,
                crate::profiler_source::MAX_TIMELINE_FRAMES,
            )?;
            let (options, range, _) = range_state(world);
            let threads = options.threads.clone();
            let count = count_visible_spans(&strip, range, threads.as_deref());
            deliver(world, "timeline_spans", count, want, TIMELINE_BYTES, || {
                csv_table::timeline_spans_csv(&strip, range, threads.as_deref())
                    .map(|(text, _)| text)
                    .map_err(|err| refused("profiler_write_failed", err.to_string()))
            })
        }
        "gpu_memory" => {
            let (listed, _) = crate::gpu_browser::current_rows(world);
            let rows = gpu_memory_rows(&listed);
            let count = rows.len();
            deliver(world, "gpu_memory", count, want, GPU_BYTES, || {
                csv_table::gpu_memory_csv(&rows)
                    .map_err(|err| refused("profiler_write_failed", err.to_string()))
            })
        }
        _ => Err(refused(
            "profiler_bad_table",
            "`table` must be frame_history, span_table, monitors, timeline_spans or gpu_memory",
        )),
    }
}

/// `editor.profiler_export`: writes one Profiler table as CSV without opening the panel.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.profiler_export",
            tool: "editor_profiler_export",
            description: "Write one Profiler table as CSV: frame_history (the history graph), span_table (the Timeline range table), monitors (the charted counters), timeline_spans (spans in the selected range on the visible threads), or gpu_memory (the GPU resource list, largest first). span_table and timeline_spans use the panel's current range, sort, filter, and thread list. format defaults to csv. path is project-relative and must end in .csv; absent writes captures/profiler/<table>.csv. An export of more than 1000000 rows returns confirm_required and estimate_bytes until confirm is true, and then writes the file without inlining the text.",
            params: &[
                ParamSchema {
                    name: "table",
                    kind: "string",
                    required: true,
                    description: "frame_history, span_table, monitors, timeline_spans, or gpu_memory.",
                },
                ParamSchema {
                    name: "format",
                    kind: "string",
                    required: false,
                    description: "csv. Absent means csv. Any other value is profiler_bad_format.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Project-relative path ending in .csv. Absent writes captures/profiler/<table>.csv.",
                },
                ParamSchema {
                    name: "confirm",
                    kind: "boolean",
                    required: false,
                    description: "Write an export of more than 1000000 rows. Absent returns an estimate and does not write.",
                },
            ],
            result: "{ table, rows, csv?, path?, confirm_required?, estimate_bytes? }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_profiler_export as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia::telemetry::csv_table::parse_csv_table;
    use regia::telemetry::profile_capture::{
        CaptureSpan, CaptureThread, CaptureTimelineFrame, ProfileCapture,
    };

    fn code(err: &RpcError) -> String {
        error_code(err).to_owned()
    }

    fn project_world() -> (World, std::path::PathBuf) {
        let root = regia_test_utils::unique_temp_dir("profiler-csv");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        (world, root)
    }

    fn one_span_capture() -> ProfileCapture {
        ProfileCapture {
            format_version: 2,
            frames: 1,
            frame_ms: 1.0,
            cpu: Vec::new(),
            truncated: 0,
            gpu: Vec::new(),
            folded: String::new(),
            timeline: vec![CaptureTimelineFrame {
                number: 7,
                frame_ns: 1_000_000,
                dropped: 0,
                threads: vec![CaptureThread {
                    index: 0,
                    name: "main".into(),
                    spans: vec![CaptureSpan {
                        name: "sim".into(),
                        start_ns: 0,
                        end_ns: 1_000_000,
                        depth: 0,
                    }],
                }],
            }],
            timeline_truncated: 0,
        }
    }

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        let handler = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.profiler_export")
            .map(|(_, handler)| handler)
            .expect("editor.profiler_export");
        handler(world, &params)
    }

    #[test]
    fn prf_04_editor_methods_accept_csv_format() {
        let (mut world, root) = project_world();
        let missing = call(&mut world, json!({})).expect_err("table");
        assert_eq!(code(&missing), "profiler_bad_table");
        let bad = call(&mut world, json!({ "table": "frame_history", "format": "tsv" })).expect_err("format");
        assert_eq!(code(&bad), "profiler_bad_format");
        let history = call(&mut world, json!({ "table": "frame_history" })).expect("history");
        let csv = history["csv"].as_str().expect("inline csv");
        assert!(csv.starts_with("index,ms,hitch,spans\r\n"), "{csv}");
        assert_eq!(history["rows"], 0);
        assert_eq!(history["table"], "frame_history");
        assert!(root.join("captures/profiler/frame_history.csv").is_file());

        world.insert_resource(crate::profiler_source::ProfilerView::showing(
            "fixture.rprof.json",
            one_span_capture(),
        ));
        let range_methods = crate::profiler_range::methods();
        let range = range_methods
            .iter()
            .find(|(schema, _)| schema.name == "editor.profiler_range_table")
            .map(|(_, handler)| handler)
            .expect("editor.profiler_range_table");
        let plain = range(&mut world, &json!({})).expect("range json");
        assert!(plain.get("csv").is_none(), "absent format keeps the json rows");
        assert!(plain["rows"].is_array());
        let ranged = range(&mut world, &json!({ "format": "csv" })).expect("range csv");
        assert!(ranged["rows"].is_array(), "csv keeps the row array");
        let body = ranged["csv"].as_str().expect("range csv body");
        let (headers, parsed) = parse_csv_table(body).expect("parse");
        assert_eq!(headers.first().map(String::as_str), Some("name"));
        assert_eq!(
            parsed.first().and_then(|row| row.first()).map(String::as_str),
            Some("sim")
        );
        let again = parse_csv_table(body).expect("parse again");
        assert_eq!(again, (headers, parsed));

        let spans = call(&mut world, json!({ "table": "timeline_spans", "format": "csv" })).expect("spans");
        let span_csv = spans["csv"].as_str().expect("span csv");
        assert!(span_csv.contains("main,sim,0,0.000,1.000,7"), "{span_csv}");
        let monitors = call(&mut world, json!({ "table": "monitors" })).expect("monitors");
        assert!(
            monitors["csv"]
                .as_str()
                .is_some_and(|text| text.starts_with("counter,last,min,max,avg\r\n"))
        );
        let gpu = call(&mut world, json!({ "table": "gpu_memory" })).expect("gpu");
        assert!(
            gpu["csv"]
                .as_str()
                .is_some_and(|text| text.starts_with("label,kind,format,usage,"))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn prf_04_each_table_exports_csv() {
        let (mut world, root) = project_world();
        world.insert_resource(crate::profiler_source::ProfilerView::showing(
            "fixture.rprof.json",
            one_span_capture(),
        ));
        for table in [
            "frame_history",
            "span_table",
            "monitors",
            "timeline_spans",
            "gpu_memory",
        ] {
            let answer = call(&mut world, json!({ "table": table, "format": "csv" })).expect(table);
            assert_eq!(answer["table"], table);
            let body = answer["csv"].as_str().expect("body");
            let (headers, rows) = parse_csv_table(body).expect("parse");
            assert!(!headers.is_empty(), "{table}");
            assert_eq!(answer["rows"], rows.len());
            let path = answer["path"].as_str().expect("path");
            assert!(path.ends_with(".csv"), "{path}");
            let file = std::fs::read_to_string(root.join(path)).expect("file");
            assert_eq!(file, body);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
