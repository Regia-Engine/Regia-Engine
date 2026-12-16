// SPDX-License-Identifier: MPL-2.0
//! RFC 4180 CSV for profiler tables (ADR-15116).
//!
//! Every export is UTF-8 with a header row, CRLF line endings, and a `.` decimal mark. Millisecond
//! columns use three digits after the point. A non-finite number and a missing value are an empty
//! field. The writer quotes a field that contains a comma, a quote, or a line break. A field a
//! spreadsheet would treat as a formula is stored with a leading `'` (ADR-15189).

use std::fmt;
use std::io;
use std::path::Path;

use crate::profile_capture::{CaptureStripFrame, TimelineStrip};
use crate::range_analysis::{RangeTableRow, TimeRange, span_intersects_range};

/// Row count above which an export asks for confirmation before writing the file.
pub const LARGE_EXPORT_ROWS: usize = 1_000_000;

/// A frame is a hitch when it takes this many times the history median.
pub const HITCH_FACTOR: f64 = 2.0;

/// The shortest frame that can be a hitch, milliseconds.
pub const HITCH_MIN_MS: f64 = 4.0;

/// Columns of a range (span) table export.
pub const RANGE_HEADERS: [&str; 11] = [
    "name",
    "group",
    "threads",
    "count",
    "frames_present",
    "inclusive_total_ms",
    "exclusive_total_ms",
    "min_ms",
    "max_ms",
    "mean_ms",
    "median_ms",
];

/// Columns of a frame-history export.
pub const FRAME_HISTORY_HEADERS: [&str; 4] = ["index", "ms", "hitch", "spans"];

/// Columns of a monitor export.
pub const MONITOR_HEADERS: [&str; 5] = ["counter", "last", "min", "max", "avg"];

/// Columns of a GPU memory export.
pub const GPU_MEMORY_HEADERS: [&str; 12] = [
    "label", "kind", "format", "usage", "width", "height", "layers", "mips", "bytes", "count", "owner",
    "category",
];

/// Columns of a timeline-span export.
pub const TIMELINE_SPAN_HEADERS: [&str; 6] = ["thread", "name", "depth", "start_ms", "duration_ms", "frame"];

/// A CSV write or parse failure. The message is safe to show; it carries no path contents beyond
/// what the caller put in it.
#[derive(Debug)]
pub struct CsvError {
    /// What failed.
    pub message: String,
}

impl fmt::Display for CsvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CsvError {}

impl From<csv::Error> for CsvError {
    fn from(err: csv::Error) -> Self {
        Self {
            message: err.to_string(),
        }
    }
}

impl From<io::Error> for CsvError {
    fn from(err: io::Error) -> Self {
        Self {
            message: err.to_string(),
        }
    }
}

/// `true` when `format` asks for CSV. Absent means the caller keeps its JSON answer.
/// Any other text is `Err("bad_format")`.
pub fn require_csv_format(format: Option<&str>) -> Result<bool, &'static str> {
    match format.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(false),
        Some(text) if text.eq_ignore_ascii_case("csv") => Ok(true),
        Some(_) => Err("bad_format"),
    }
}

/// `true` when `rows` is large enough that a write should wait for confirmation.
#[must_use]
pub fn needs_size_confirm(rows: usize) -> bool {
    rows > LARGE_EXPORT_ROWS
}

/// A rough byte size for `rows` of about `bytes_per_row` each, including a short header.
#[must_use]
pub fn estimate_bytes(rows: usize, bytes_per_row: usize) -> u64 {
    64_u64.saturating_add((rows as u64).saturating_mul(bytes_per_row as u64))
}

/// Three-decimal milliseconds, or empty when `ms` is not finite.
#[must_use]
pub fn format_ms(ms: f64) -> String {
    if ms.is_finite() {
        format!("{ms:.3}")
    } else {
        String::new()
    }
}

/// Median of the finite samples, milliseconds. An even count averages the two middle values.
/// Empty input is `0`.
#[must_use]
pub fn median_ms(samples: &[f64]) -> f64 {
    let mut ms: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if ms.is_empty() {
        return 0.0;
    }
    ms.sort_by(f64::total_cmp);
    let mid = ms.len() / 2;
    if ms.len().is_multiple_of(2) {
        (ms[mid - 1] + ms[mid]) / 2.0
    } else {
        ms[mid]
    }
}

/// Hitch threshold for frame times: [`HITCH_FACTOR`] times the median, at least [`HITCH_MIN_MS`].
#[must_use]
pub fn hitch_threshold_ms(samples: &[f64]) -> f64 {
    (median_ms(samples) * HITCH_FACTOR).max(HITCH_MIN_MS)
}

/// `true` when `ms` is slower than `threshold_ms`.
#[must_use]
pub fn frame_is_hitch(ms: f64, threshold_ms: f64) -> bool {
    ms.is_finite() && ms > threshold_ms
}

/// One frame-history row.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameHistoryRow {
    /// Index in the retained history, oldest first.
    pub index: u64,
    /// Frame time, milliseconds.
    pub ms: f64,
    /// Whether the frame is a hitch against the history threshold.
    pub hitch: bool,
    /// Costliest spans as `(name, inclusive ms)`.
    pub spans: Vec<(String, f64)>,
}

/// One monitor row. `None` statistics become empty fields.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorCsvRow {
    /// Counter name.
    pub counter: String,
    /// Newest sample.
    pub last: Option<f64>,
    /// Smallest sample.
    pub min: Option<f64>,
    /// Largest sample.
    pub max: Option<f64>,
    /// Mean of the kept samples.
    pub avg: Option<f64>,
}

/// One GPU memory row. Extent fields are empty when the resource has no extent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuMemoryCsvRow {
    /// Resource label.
    pub label: String,
    /// Kind name (`texture`, `buffer`, …).
    pub kind: String,
    /// Texel format, or empty.
    pub format: String,
    /// Usage flags text, or empty.
    pub usage: String,
    /// Width in texels, or empty.
    pub width: String,
    /// Height in texels, or empty.
    pub height: String,
    /// Array layers, or empty.
    pub layers: String,
    /// Mip levels, or empty.
    pub mips: String,
    /// Size in bytes.
    pub bytes: u64,
    /// Allocation count.
    pub count: u32,
    /// Owning subsystem.
    pub owner: String,
    /// Memory category.
    pub category: String,
}

/// `true` when `text` is a leading `-` followed by a plain decimal (`-12` or `-12.5`).
///
/// Those cells stay numbers. Any other leading `-` is a formula marker.
fn is_plain_negative_decimal(text: &str) -> bool {
    let Some(body) = text.strip_prefix('-') else {
        return false;
    };
    if body.is_empty() {
        return false;
    }
    let (whole, frac) = match body.split_once('.') {
        Some((whole, frac)) => (whole, Some(frac)),
        None => (body, None),
    };
    !whole.is_empty()
        && whole.bytes().all(|byte| byte.is_ascii_digit())
        && frac.is_none_or(|frac| frac.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Prefixes `'` when `text` would be a spreadsheet formula (ADR-15189).
///
/// The markers are `=`, `+`, `@`, tab and carriage return, plus a leading `-` that is not a
/// plain decimal. The apostrophe is part of the stored field. A spreadsheet hides it and
/// treats the cell as text.
fn neutralize_formula(text: &str) -> std::borrow::Cow<'_, str> {
    let Some(first) = text.chars().next() else {
        return std::borrow::Cow::Borrowed(text);
    };
    let marker =
        matches!(first, '=' | '+' | '@' | '\t' | '\r') || (first == '-' && !is_plain_negative_decimal(text));
    if !marker {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut owned = String::with_capacity(text.len() + 1);
    owned.push('\'');
    owned.push_str(text);
    std::borrow::Cow::Owned(owned)
}

fn cell_bytes(raw: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(raw) else {
        return raw.to_vec();
    };
    match neutralize_formula(text) {
        std::borrow::Cow::Borrowed(same) => same.as_bytes().to_vec(),
        std::borrow::Cow::Owned(owned) => owned.into_bytes(),
    }
}

/// Writes `headers` and `rows` as RFC 4180 CSV (CRLF, UTF-8).
///
/// A field that starts with `=`, `+`, `@`, tab or CR, or with a `-` that is not a plain
/// decimal, is stored with a leading `'`.
pub fn records_to_csv<R, F>(headers: &[&str], rows: R) -> Result<String, CsvError>
where
    R: IntoIterator<Item = F>,
    F: IntoIterator,
    F::Item: AsRef<[u8]>,
{
    let mut buf = Vec::new();
    {
        let mut writer = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(&mut buf);
        let header_cells: Vec<Vec<u8>> = headers
            .iter()
            .map(|header| cell_bytes(header.as_bytes()))
            .collect();
        writer.write_record(&header_cells)?;
        for row in rows {
            let cells: Vec<Vec<u8>> = row.into_iter().map(|cell| cell_bytes(cell.as_ref())).collect();
            writer.write_record(&cells)?;
        }
        writer.flush()?;
    }
    String::from_utf8(buf).map_err(|err| CsvError {
        message: err.to_string(),
    })
}

fn opt_ms(value: Option<f64>) -> String {
    value.map(format_ms).unwrap_or_default()
}

/// CSV of range-table rows, in the order given (the caller's current sort).
pub fn range_rows_csv(rows: &[RangeTableRow]) -> Result<String, CsvError> {
    let records = rows.iter().map(|row| {
        vec![
            row.name.clone(),
            row.group.clone().unwrap_or_default(),
            row.threads.join(";"),
            row.count.to_string(),
            row.frames_present.to_string(),
            format_ms(row.inclusive_total_ms),
            format_ms(row.exclusive_total_ms),
            format_ms(row.min_ms),
            format_ms(row.max_ms),
            format_ms(row.mean_ms),
            format_ms(row.median_ms),
        ]
    });
    records_to_csv(&RANGE_HEADERS, records)
}

fn spans_field(spans: &[(String, f64)]) -> String {
    spans
        .iter()
        .map(|(name, ms)| format!("{name}={}", format_ms(*ms)))
        .collect::<Vec<_>>()
        .join(";")
}

/// CSV of frame-history rows, oldest first.
pub fn frame_history_csv(rows: &[FrameHistoryRow]) -> Result<String, CsvError> {
    let records = rows.iter().map(|row| {
        vec![
            row.index.to_string(),
            format_ms(row.ms),
            if row.hitch { "true" } else { "false" }.to_owned(),
            spans_field(&row.spans),
        ]
    });
    records_to_csv(&FRAME_HISTORY_HEADERS, records)
}

/// CSV of monitor rows.
pub fn monitors_csv(rows: &[MonitorCsvRow]) -> Result<String, CsvError> {
    let records = rows.iter().map(|row| {
        vec![
            row.counter.clone(),
            opt_ms(row.last),
            opt_ms(row.min),
            opt_ms(row.max),
            opt_ms(row.avg),
        ]
    });
    records_to_csv(&MONITOR_HEADERS, records)
}

/// CSV of GPU memory rows (caller orders them, usually largest first).
pub fn gpu_memory_csv(rows: &[GpuMemoryCsvRow]) -> Result<String, CsvError> {
    let records = rows.iter().map(|row| {
        vec![
            row.label.clone(),
            row.kind.clone(),
            row.format.clone(),
            row.usage.clone(),
            row.width.clone(),
            row.height.clone(),
            row.layers.clone(),
            row.mips.clone(),
            row.bytes.to_string(),
            row.count.to_string(),
            row.owner.clone(),
            row.category.clone(),
        ]
    });
    records_to_csv(&GPU_MEMORY_HEADERS, records)
}

fn frame_number_at(frames: &[CaptureStripFrame], start_ns: u64) -> String {
    if let Some(frame) = frames.iter().find(|frame| {
        let end = frame.start_ns.saturating_add(frame.span_ns);
        start_ns >= frame.start_ns && start_ns < end
    }) {
        return frame.number.to_string();
    }
    frames
        .iter()
        .rev()
        .find(|frame| frame.start_ns <= start_ns)
        .map(|frame| frame.number.to_string())
        .unwrap_or_default()
}

/// CSV of timeline spans on `strip`.
///
/// `range` keeps spans that intersect it; `None` keeps every span. `visible_threads` is an
/// allow-list (`None` means every thread; an empty list means none). Returns the text and the
/// row count.
pub fn timeline_spans_csv(
    strip: &TimelineStrip,
    range: Option<TimeRange>,
    visible_threads: Option<&[String]>,
) -> Result<(String, usize), CsvError> {
    // Start time, then thread, then depth: the same order a time-sorted timeline reads.
    let mut records: Vec<(u64, String, u16, Vec<String>)> = Vec::new();
    for thread in &strip.combined.threads {
        if let Some(allow) = visible_threads
            && !allow.iter().any(|name| name == &thread.name)
        {
            continue;
        }
        for span in &thread.spans {
            if let Some(range) = range
                && !span_intersects_range(span, range)
            {
                continue;
            }
            let duration_ns = span.end_ns.saturating_sub(span.start_ns);
            records.push((
                span.start_ns,
                thread.name.clone(),
                span.depth,
                vec![
                    thread.name.clone(),
                    span.name.clone(),
                    span.depth.to_string(),
                    format_ms(span.start_ns as f64 / 1.0e6),
                    format_ms(duration_ns as f64 / 1.0e6),
                    frame_number_at(&strip.frames, span.start_ns),
                ],
            ));
        }
    }
    records.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.get(1).cmp(&b.3.get(1)))
    });
    let count = records.len();
    let text = records_to_csv(&TIMELINE_SPAN_HEADERS, records.into_iter().map(|row| row.3))?;
    Ok((text, count))
}

/// Parses `text` into `(headers, rows)`. The reader accepts CRLF and LF.
pub fn parse_csv_table(text: &str) -> Result<(Vec<String>, Vec<Vec<String>>), CsvError> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(text.as_bytes());
    let headers = reader.headers()?.iter().map(str::to_owned).collect::<Vec<_>>();
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record?;
        rows.push(record.iter().map(str::to_owned).collect());
    }
    Ok((headers, rows))
}

/// Writes `text` to `path` through a temporary file and a rename.
pub fn write_csv_file(path: &Path, text: &str) -> Result<(), CsvError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    crate::write_atomic(path, text).map_err(CsvError::from)
}

/// `true` when every record separator is CRLF.
///
/// A quoted field may contain a line break. Those breaks are field data, not record separators,
/// so they do not have to be CRLF.
#[must_use]
pub fn is_crlf(text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    if !text.ends_with("\r\n") {
        return false;
    }
    let bytes = text.as_bytes();
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if quoted && bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                quoted = !quoted;
            }
            b'\n' if !quoted && (i == 0 || bytes[i - 1] != b'\r') => return false,
            _ => {}
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_capture::{CaptureSpan, CaptureThread, CaptureTimelineFrame, timeline_strip};
    use crate::range_analysis::SpanRef;

    fn span_ref() -> SpanRef {
        SpanRef {
            name: "work".to_owned(),
            thread: "main".to_owned(),
            thread_index: 0,
            span_index: 0,
            frame: Some(1),
            start_ns: 0,
            end_ns: 1_000_000,
            duration_ms: 1.0,
            depth: 0,
        }
    }

    fn row(name: &str, group: Option<&str>, inclusive: f64) -> RangeTableRow {
        RangeTableRow {
            name: name.to_owned(),
            group: group.map(str::to_owned),
            threads: vec!["main".to_owned(), "worker".to_owned()],
            count: 2,
            frames_present: 1,
            inclusive_total_ms: inclusive,
            exclusive_total_ms: inclusive / 2.0,
            min_ms: 0.5,
            max_ms: inclusive,
            mean_ms: inclusive / 2.0,
            median_ms: 0.75,
            longest: span_ref(),
            shortest: span_ref(),
        }
    }

    #[test]
    fn prf_04_range_table_csv_round_trip() {
        let rows = vec![
            row("render", None, 2.5),
            row("say \"hi\", now", Some("main"), 1.25),
        ];
        let text = range_rows_csv(&rows).expect("csv");
        assert!(is_crlf(&text), "range csv must use CRLF");
        let (headers, parsed) = parse_csv_table(&text).expect("parse");
        assert_eq!(headers, RANGE_HEADERS);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0][0], "render");
        assert_eq!(parsed[0][1], "");
        assert_eq!(parsed[0][2], "main;worker");
        assert_eq!(parsed[0][3], "2");
        assert_eq!(parsed[0][5], "2.500");
        assert_eq!(parsed[0][6], "1.250");
        assert_eq!(parsed[1][0], "say \"hi\", now");
        assert_eq!(parsed[1][1], "main");
        assert_eq!(parsed[1][5], "1.250");
        assert!(
            text.contains("\"say \"\"hi\"\", now\""),
            "quotes and commas are escaped"
        );
    }

    #[test]
    fn prf_04_formula_injection_is_prefixed() {
        let text = records_to_csv(
            &["name", "ms"],
            [
                vec!["=HYPERLINK(\"http://example.test\")", "-1.250"],
                vec!["+cmd", "-2+3"],
                vec!["@SUM(A1)", "1.000"],
                vec!["\t=1", "\r=2"],
            ],
        )
        .expect("csv");
        assert!(is_crlf(&text));
        let (headers, rows) = parse_csv_table(&text).expect("parse");
        assert_eq!(headers, vec!["name".to_owned(), "ms".to_owned()]);
        assert_eq!(rows[0][0], "'=HYPERLINK(\"http://example.test\")");
        assert_eq!(rows[0][1], "-1.250", "a plain negative decimal stays a number");
        assert_eq!(rows[1][0], "'+cmd");
        assert_eq!(rows[1][1], "'-2+3");
        assert_eq!(rows[2][0], "'@SUM(A1)");
        assert_eq!(rows[2][1], "1.000");
        assert_eq!(rows[3][0], "'\t=1");
        assert_eq!(rows[3][1], "'\r=2");
    }

    #[test]
    fn prf_04_csv_quoting_and_crlf() {
        let text = records_to_csv(&["name", "note"], [vec!["a,b", "line\nbreak"]]).expect("csv");
        assert!(is_crlf(&text));
        let (headers, rows) = parse_csv_table(&text).expect("parse");
        assert_eq!(headers, vec!["name".to_owned(), "note".to_owned()]);
        assert_eq!(rows, vec![vec!["a,b".to_owned(), "line\nbreak".to_owned()]]);
        assert_eq!(format_ms(f64::NAN), "");
        assert_eq!(format_ms(1.0), "1.000");
        assert!(!require_csv_format(None).expect("absent"));
        assert!(require_csv_format(Some("csv")).expect("csv"));
        assert_eq!(require_csv_format(Some("json")), Err("bad_format"));
    }

    fn capture_span(name: &str, start_us: u64, end_us: u64) -> CaptureSpan {
        CaptureSpan {
            name: name.to_owned(),
            start_ns: start_us * 1_000,
            end_ns: end_us * 1_000,
            depth: 0,
        }
    }

    #[test]
    fn prf_04_timeline_spans_respect_range_and_threads() {
        let frames = vec![
            CaptureTimelineFrame {
                number: 3,
                frame_ns: 2_000_000,
                dropped: 0,
                threads: vec![
                    CaptureThread {
                        index: 0,
                        name: "main".to_owned(),
                        spans: vec![
                            capture_span("early", 100, 400),
                            capture_span("late", 1_500, 1_800),
                        ],
                    },
                    CaptureThread {
                        index: 1,
                        name: "gpu".to_owned(),
                        spans: vec![capture_span("pass", 200, 600)],
                    },
                ],
            },
            CaptureTimelineFrame {
                number: 4,
                frame_ns: 2_000_000,
                dropped: 0,
                threads: vec![CaptureThread {
                    index: 0,
                    name: "main".to_owned(),
                    spans: vec![capture_span("next", 100, 300)],
                }],
            },
        ];
        let strip = timeline_strip(&frames);
        let range = TimeRange::new(0, 1_000_000);
        let (text, count) = timeline_spans_csv(&strip, Some(range), Some(&["main".to_owned()])).expect("csv");
        assert_eq!(
            count, 1,
            "only the early main span intersects the first millisecond"
        );
        let (_, rows) = parse_csv_table(&text).expect("parse");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], "main");
        assert_eq!(rows[0][1], "early");
        assert_eq!(rows[0][2], "0");
        assert_eq!(rows[0][5], "3");
        let (all, all_count) = timeline_spans_csv(&strip, None, None).expect("all");
        assert_eq!(all_count, 4);
        let (_, all_rows) = parse_csv_table(&all).expect("parse all");
        assert_eq!(all_rows[3][1], "next");
        assert_eq!(all_rows[3][5], "4");
        let (_, none) = timeline_spans_csv(&strip, None, Some(&[])).expect("empty allow");
        assert_eq!(none, 0);
    }

    #[test]
    fn prf_04_large_export_asks_for_confirm() {
        assert!(!needs_size_confirm(0));
        assert!(!needs_size_confirm(LARGE_EXPORT_ROWS));
        assert!(needs_size_confirm(LARGE_EXPORT_ROWS + 1));
        let threshold = hitch_threshold_ms(&[1.0, 3.0, 10.0]);
        assert!(frame_is_hitch(10.0, threshold));
        assert!(!frame_is_hitch(1.0, threshold));
        let history = frame_history_csv(&[FrameHistoryRow {
            index: 0,
            ms: 10.0,
            hitch: true,
            spans: vec![("draw".to_owned(), 4.5)],
        }])
        .expect("history");
        let (_, rows) = parse_csv_table(&history).expect("parse");
        assert_eq!(
            rows[0],
            vec![
                "0".to_owned(),
                "10.000".to_owned(),
                "true".to_owned(),
                "draw=4.500".to_owned()
            ]
        );
        let monitors = monitors_csv(&[MonitorCsvRow {
            counter: "draw_calls".to_owned(),
            last: Some(3.0),
            min: None,
            max: Some(f64::INFINITY),
            avg: Some(2.5),
        }])
        .expect("monitors");
        let (_, mrows) = parse_csv_table(&monitors).expect("parse monitors");
        assert_eq!(mrows[0][0], "draw_calls");
        assert_eq!(mrows[0][1], "3.000");
        assert_eq!(mrows[0][2], "");
        assert_eq!(mrows[0][3], "");
        assert_eq!(mrows[0][4], "2.500");
    }

    #[test]
    fn prf_04_gpu_memory_csv_round_trip() {
        let text = gpu_memory_csv(&[GpuMemoryCsvRow {
            label: "color, target".to_owned(),
            kind: "render_target".to_owned(),
            format: "Rgba8Unorm".to_owned(),
            usage: "RENDER_ATTACHMENT".to_owned(),
            width: "64".to_owned(),
            height: "32".to_owned(),
            layers: "1".to_owned(),
            mips: "1".to_owned(),
            bytes: 8192,
            count: 1,
            owner: "render".to_owned(),
            category: "render_targets".to_owned(),
        }])
        .expect("gpu");
        let (headers, rows) = parse_csv_table(&text).expect("parse");
        assert_eq!(headers, GPU_MEMORY_HEADERS);
        assert_eq!(rows[0][0], "color, target");
        assert_eq!(rows[0][8], "8192");
        assert!(is_crlf(&text));
    }
}
