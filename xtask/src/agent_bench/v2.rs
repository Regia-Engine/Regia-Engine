// SPDX-License-Identifier: MPL-2.0
//! Agent benchmark v2 (ADR-16402): the pixel-region predicate, per-task cost, and the trend reader.
//!
//! v1 task files and v1 score records stay valid. A new field (`kind`, `time_budget_s`, or a
//! `pixel_region` check) requires `format_version = 2`. The pixel predicate counts pixels that
//! differ from a background color inside a rectangle; the fixture frames put those pixels where
//! text would sit. There is no character recognition.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use super::{Report, TaskOutcome};

/// `kind` of a single-feature task, and the default when a file omits `kind`.
pub const KIND_FEATURE: &str = "feature";

/// `kind` of a capstone task. Capstones are scored on their own line.
pub const KIND_CAPSTONE: &str = "capstone";

/// A rectangle inside a screenshot: either a fraction of the frame or integer pixels.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PixelRect {
    /// `[x, y, width, height]` as fractions of the frame, each in `0..=1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized: Option<[f64; 4]>,
    /// `[x, y, width, height]` in pixels from the top left of the frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixels: Option<[u32; 4]>,
}

/// The name of a v2 field present on a v1 document, if any.
///
/// Presence counts even when the value is the default (`kind = "feature"`), so a v1 file cannot
/// grow a new key and still claim to be v1.
#[must_use]
pub fn v1_new_field(raw: &toml::Value) -> Option<&'static str> {
    let table = raw.as_table()?;
    if table.contains_key("kind") {
        return Some("kind");
    }
    if table.contains_key("time_budget_s") {
        return Some("time_budget_s");
    }
    let checks = table.get("check").and_then(toml::Value::as_array)?;
    for check in checks {
        let kind = check
            .get("expect")
            .and_then(|expect| expect.get("kind"))
            .and_then(toml::Value::as_str);
        if kind == Some("pixel_region") {
            return Some("pixel_region");
        }
    }
    None
}

/// Checks a `pixel_region` predicate's numbers. The image size is not known yet, so a rect that
/// later clamps to nothing fails at evaluation, not here.
///
/// # Errors
/// Both region forms are set, neither is set, a component is out of range, or `min_fraction` is
/// outside `0..=1`.
pub fn validate_pixel_predicate(region: &PixelRect, min_fraction: f64) -> Result<()> {
    match (region.normalized, region.pixels) {
        (Some(norm), None) => {
            if norm.iter().any(|n| !n.is_finite() || !(0.0..=1.0).contains(n)) {
                bail!("pixel_region normalized rect components must be finite and in 0..=1");
            }
            if norm[2] <= 0.0 || norm[3] <= 0.0 {
                bail!("pixel_region normalized width and height must be > 0");
            }
        }
        (None, Some(px)) => {
            if px[2] == 0 || px[3] == 0 {
                bail!("pixel_region pixel width and height must be > 0");
            }
        }
        (Some(_), Some(_)) => bail!("pixel_region region sets both normalized and pixels"),
        (None, None) => bail!("pixel_region region needs normalized or pixels"),
    }
    if !min_fraction.is_finite() || !(0.0..=1.0).contains(&min_fraction) {
        bail!("pixel_region min_fraction must be finite and in 0..=1");
    }
    Ok(())
}

/// `tool_list` is `full`, `compact`, or `toolsets:` plus comma-separated names.
///
/// # Errors
/// Any other shape, an empty name, or a name outside ascii letters, digits, `_` and `-`.
pub fn validate_tool_list(value: &str) -> Result<()> {
    if value == "full" || value == "compact" {
        return Ok(());
    }
    let Some(names) = value.strip_prefix("toolsets:") else {
        bail!("tool_list must be \"full\", \"compact\", or \"toolsets:<names>\"");
    };
    if names.is_empty() {
        bail!("toolsets: needs at least one name");
    }
    for part in names.split(',') {
        if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            bail!("tool set name {part:?} must be letters, digits, '_' or '-'");
        }
    }
    Ok(())
}

/// Refuses a token count of 0. An absent count stays absent; storing 0 would look like a real report.
///
/// # Errors
/// `tokens_in` or `tokens_out` is `Some(0)`.
pub fn reject_zero_tokens(tokens_in: Option<u64>, tokens_out: Option<u64>) -> Result<()> {
    if tokens_in == Some(0) {
        bail!("tokens_in is 0; omit --tokens-in when the client does not report tokens");
    }
    if tokens_out == Some(0) {
        bail!("tokens_out is 0; omit --tokens-out when the client does not report tokens");
    }
    Ok(())
}

/// Writes the token counts and, when `errors` is `Some`, the protocol-error count. `Some(0)` errors
/// is a real count of zero. Token zeros are refused.
///
/// # Errors
/// A token count of 0.
pub fn apply_task_cost(
    outcome: &mut TaskOutcome,
    tokens_in: Option<u64>,
    tokens_out: Option<u64>,
    errors: Option<u64>,
) -> Result<()> {
    reject_zero_tokens(tokens_in, tokens_out)?;
    outcome.tokens_in = tokens_in;
    outcome.tokens_out = tokens_out;
    if let Some(count) = errors {
        outcome.errors = Some(count);
    }
    Ok(())
}

/// Milliseconds from `started_ms` to `ended_ms`. `None` when the end is earlier than the start.
#[must_use]
pub fn wall_between(started_ms: u64, ended_ms: u64) -> Option<u64> {
    ended_ms.checked_sub(started_ms)
}

/// Unix time in milliseconds, or `None` when the clock is before the unix epoch.
#[must_use]
pub fn unix_millis_now() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
}

/// Sets `time_note` when `wall_ms` is over `budget_s` seconds. The note says the overrun is listed
/// and is not a failure. `pass` is left alone. A missing wall time or a missing budget clears the note.
pub fn note_time_budget(outcome: &mut TaskOutcome, budget_s: Option<u32>) {
    outcome.time_note = None;
    let (Some(budget), Some(wall)) = (budget_s, outcome.wall_ms) else {
        return;
    };
    let limit_ms = u64::from(budget).saturating_mul(1000);
    if wall > limit_ms {
        outcome.time_note = Some(format!(
            "wall time {wall} ms is over the soft budget of {budget} s; listed, not a failure"
        ));
    }
}

/// The sum of every item, or `None` when the iterator is empty or any item is `None`.
///
/// A missing per-task count must not become a published total: a partial sum would read as complete.
#[must_use]
pub fn sum_reported<I>(values: I) -> Option<u64>
where
    I: IntoIterator<Item = Option<u64>>,
{
    let mut total = 0u64;
    let mut seen = false;
    for value in values {
        seen = true;
        total = total.saturating_add(value?);
    }
    if seen { Some(total) } else { None }
}

/// Decodes a standard base64 string (RFC 4648 alphabet, optional `=` padding, whitespace ignored).
///
/// # Errors
/// A character outside the alphabet, a bad padding length, or a leftover sextet.
pub fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    fn val(byte: u8) -> Result<u8, String> {
        match byte {
            b'A'..=b'Z' => Ok(byte - b'A'),
            b'a'..=b'z' => Ok(byte - b'a' + 26),
            b'0'..=b'9' => Ok(byte - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!(
                "base64 character {:?} is not in the alphabet",
                byte as char
            )),
        }
    }
    let bytes: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(format!("base64 length {} is not a multiple of 4", bytes.len()));
    }
    let (groups, _) = bytes.as_chunks::<4>();
    let mut out = Vec::with_capacity(groups.len() * 3);
    for chunk in groups {
        let pad = chunk.iter().rev().take_while(|b| **b == b'=').count();
        if pad > 2 || chunk[..4 - pad].contains(&b'=') {
            return Err("base64 padding is not at the end of a group".into());
        }
        let mut n = 0u32;
        for (i, byte) in chunk.iter().enumerate() {
            let v = if *byte == b'=' { 0 } else { u32::from(val(*byte)?) };
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad == 0 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

/// Encodes bytes as standard base64 with `=` padding.
#[must_use]
pub fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        let n =
            (u32::from(data[index]) << 16) | (u32::from(data[index + 1]) << 8) | u32::from(data[index + 2]);
        for shift in [18, 12, 6, 0] {
            out.push(TABLE[((n >> shift) & 63) as usize] as char);
        }
        index += 3;
    }
    let rest = &data[index..];
    if rest.len() == 1 {
        let n = u32::from(rest[0]) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rest.len() == 2 {
        let n = (u32::from(rest[0]) << 16) | (u32::from(rest[1]) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

/// An 8-bit RGB image, row-major, three bytes per pixel.
struct RgbImage {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

/// Encodes an 8-bit RGB buffer as a PNG for the fixture-frame tests.
#[cfg(test)]
fn encode_rgb_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| format!("rgb buffer size overflows for {width} by {height}"))?;
    if rgb.len() != expected {
        return Err(format!("rgb buffer is not {width} by {height}"));
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgb).map_err(|e| e.to_string())?;
    drop(writer);
    Ok(out)
}

fn decode_png_rgb(bytes: &[u8]) -> Result<RgbImage, String> {
    let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?
        .to_rgb8();
    Ok(RgbImage {
        width: decoded.width(),
        height: decoded.height(),
        rgb: decoded.into_raw(),
    })
}

fn png_bytes(value: &Value) -> Result<Vec<u8>, String> {
    let text = match value {
        Value::String(text) => text.as_str(),
        Value::Object(map) => map
            .get("png_base64")
            .and_then(Value::as_str)
            .ok_or("screenshot object has no png_base64 string")?,
        _ => return Err("screenshot value must be a base64 PNG string or an object with png_base64".into()),
    };
    decode_base64(text)
}

/// Inclusive-exclusive pixel rect clamped to the image. `(x, y, width, height)`.
fn clamped_rect(region: &PixelRect, width: u32, height: u32) -> Result<(u32, u32, u32, u32), String> {
    let (x0, y0, x1, y1) = if let Some(norm) = region.normalized {
        let x0 = (norm[0] * f64::from(width)).floor();
        let y0 = (norm[1] * f64::from(height)).floor();
        let x1 = ((norm[0] + norm[2]) * f64::from(width)).ceil();
        let y1 = ((norm[1] + norm[3]) * f64::from(height)).ceil();
        (x0, y0, x1, y1)
    } else if let Some(px) = region.pixels {
        (
            f64::from(px[0]),
            f64::from(px[1]),
            f64::from(px[0].saturating_add(px[2])),
            f64::from(px[1].saturating_add(px[3])),
        )
    } else {
        return Err("pixel_region has no rectangle".into());
    };
    let clamp = |n: f64, limit: u32| -> u32 {
        if !n.is_finite() || n <= 0.0 {
            0
        } else if n >= f64::from(limit) {
            limit
        } else {
            n as u32
        }
    };
    let left = clamp(x0, width);
    let top = clamp(y0, height);
    let right = clamp(x1, width);
    let bottom = clamp(y1, height);
    let w = right.saturating_sub(left);
    let h = bottom.saturating_sub(top);
    Ok((left, top, w, h))
}

/// Judges a screenshot value against a pixel-region predicate.
///
/// A pixel differs when any channel's absolute difference from `background` is greater than
/// `tolerance`. The region is clamped to the image; a clamp that leaves no pixels fails.
#[must_use]
pub fn judge_pixels(
    region: &PixelRect,
    background: [u8; 3],
    tolerance: u8,
    min_fraction: f64,
    value: &Value,
) -> (bool, String) {
    let bytes = match png_bytes(value) {
        Ok(bytes) => bytes,
        Err(e) => return (false, e),
    };
    let image = match decode_png_rgb(&bytes) {
        Ok(image) => image,
        Err(e) => return (false, format!("png: {e}")),
    };
    let (x, y, rw, rh) = match clamped_rect(region, image.width, image.height) {
        Ok(rect) => rect,
        Err(e) => return (false, e),
    };
    if rw == 0 || rh == 0 {
        return (false, "the region has no pixels inside the image".into());
    }
    let mut differ = 0u64;
    let stride = image.width as usize * 3;
    for row in y..y + rh {
        let start = row as usize * stride + x as usize * 3;
        let end = start + rw as usize * 3;
        let (pixels, _) = image.rgb[start..end].as_chunks::<3>();
        for px in pixels {
            let d0 = px[0].abs_diff(background[0]);
            let d1 = px[1].abs_diff(background[1]);
            let d2 = px[2].abs_diff(background[2]);
            if d0 > tolerance || d1 > tolerance || d2 > tolerance {
                differ += 1;
            }
        }
    }
    let area = u64::from(rw) * u64::from(rh);
    let fraction = differ as f64 / area as f64;
    let pass = fraction >= min_fraction;
    (
        pass,
        format!("{differ} of {area} pixels differ ({fraction:.4}); want at least {min_fraction}"),
    )
}

/// One row of `cargo xtask agent-bench --trend`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrendRow {
    /// Score file name.
    pub file: String,
    /// `YYYY-MM-DD` taken from the file name, or empty when the name has none.
    pub date: String,
    /// `regia_version` from the record, or empty when the record has none.
    pub regia_version: String,
    /// `model` from the record, or the file name after the date.
    pub model: String,
    /// `tool_list` from the record, or empty.
    pub tool_list: String,
    /// Single-feature pass rate. A v1 record uses its stored `success_rate`.
    pub feature_rate: f64,
    /// Capstone pass rate when the record has at least one capstone.
    pub capstone_rate: Option<f64>,
    /// Median `oracle_calls` across the record's tasks.
    pub median_calls: f64,
    /// Total wall time from the record, when every task reported one.
    pub wall_ms: Option<u64>,
    /// The single-feature rate dropped from the previous row with the same model and tool list.
    pub flagged_drop: bool,
}

/// Median of `calls`. An even count averages the two middle values. Empty is `0.0`.
#[must_use]
pub fn median_calls(calls: &[usize]) -> f64 {
    if calls.is_empty() {
        return 0.0;
    }
    let mut sorted = calls.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n.is_multiple_of(2) {
        let mid = n / 2;
        (sorted[mid - 1] as f64 + sorted[mid] as f64) / 2.0
    } else {
        sorted[n / 2] as f64
    }
}

fn file_date(stem: &str) -> &str {
    let bytes = stem.as_bytes();
    if stem.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..10].iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        &stem[..10]
    } else {
        ""
    }
}

fn model_of(report: &Report, stem: &str) -> String {
    if let Some(model) = &report.model
        && !model.is_empty()
    {
        return model.clone();
    }
    if stem.len() > 11 && stem.as_bytes().get(10) == Some(&b'-') && file_date(stem).len() == 10 {
        return stem[11..].to_string();
    }
    String::new()
}

fn row_of(path: &Path, report: &Report) -> TrendRow {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let calls: Vec<usize> = report.tasks.iter().map(|t| t.oracle_calls).collect();
    TrendRow {
        file: path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string(),
        date: file_date(&stem).to_string(),
        regia_version: report.regia_version.clone().unwrap_or_default(),
        model: model_of(report, &stem),
        tool_list: report.tool_list.clone().unwrap_or_default(),
        feature_rate: report.feature_rate.unwrap_or(report.success_rate),
        capstone_rate: report
            .capstone_rate
            .filter(|_| report.capstone_total.unwrap_or(0) > 0),
        median_calls: median_calls(&calls),
        wall_ms: report.wall_ms,
        flagged_drop: false,
    }
}

fn mark_drops(rows: &mut [TrendRow]) {
    for i in 1..rows.len() {
        let prev_model = rows[i - 1].model.clone();
        let prev_tools = rows[i - 1].tool_list.clone();
        let prev_rate = rows[i - 1].feature_rate;
        let row = &mut rows[i];
        row.flagged_drop = !row.model.is_empty()
            && row.model == prev_model
            && !row.tool_list.is_empty()
            && row.tool_list == prev_tools
            && row.feature_rate < prev_rate;
    }
}

/// Reads every `*.json` score in `dir`, oldest date first, and flags planted drops.
///
/// # Errors
/// An unreadable directory or file, a file that is not a score record, or a `format_version`
/// other than 1 or 2.
pub fn load_trend(dir: &Path) -> Result<Vec<TrendRow>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort_by(|a, b| {
        let sa = a.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let sb = b.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        file_date(sa).cmp(file_date(sb)).then(sa.cmp(sb))
    });
    let mut rows = Vec::new();
    for path in files {
        let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
        let report: Report =
            serde_json::from_str(&text).with_context(|| format!("{}: not a score record", path.display()))?;
        if report.format_version != 1 && report.format_version != 2 {
            bail!(
                "{}: format_version {} is not 1 or 2",
                path.display(),
                report.format_version
            );
        }
        rows.push(row_of(&path, &report));
    }
    mark_drops(&mut rows);
    Ok(rows)
}

/// The text table of a trend, one record per row. A flagged drop ends with `DROP`.
#[must_use]
pub fn trend_table(rows: &[TrendRow]) -> String {
    let mut out = String::from(
        "date        version  model  tool_list  feature  capstone  median_calls  wall_ms  note\n",
    );
    for row in rows {
        let caps = row
            .capstone_rate
            .map(|r| format!("{:.0}%", r * 100.0))
            .unwrap_or_default();
        let wall = row.wall_ms.map(|n| n.to_string()).unwrap_or_default();
        let note = if row.flagged_drop { "DROP" } else { "" };
        out.push_str(&format!(
            "{:<10}  {:<7}  {:<5}  {:<9}  {:>6.0}%  {:>8}  {:>12.1}  {:>7}  {note}\n",
            row.date,
            row.regia_version,
            row.model,
            row.tool_list,
            row.feature_rate * 100.0,
            caps,
            row.median_calls,
            wall
        ));
    }
    out
}

/// Prints the trend of `dir`. A flagged drop is a column, not a failed exit.
///
/// # Errors
/// [`load_trend`] failed, or the JSON could not be written.
pub fn print_trend(dir: &Path, json: bool) -> Result<ExitCode> {
    let rows = load_trend(dir)?;
    if json {
        let text = serde_json::to_string_pretty(&rows).context("serializing the trend")?;
        println!("{text}");
    } else {
        print!("{}", trend_table(&rows));
    }
    let drops = rows.iter().filter(|r| r.flagged_drop).count();
    if drops > 0 {
        eprintln!("agent-bench: {drops} pass-rate drop(s) flagged");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rect_norm() -> PixelRect {
        PixelRect {
            normalized: Some([0.0, 0.0, 0.5, 0.5]),
            pixels: None,
        }
    }

    fn frame(fill: impl Fn(u32, u32) -> [u8; 3]) -> Value {
        let mut rgb = Vec::with_capacity(8 * 8 * 3);
        for y in 0..8 {
            for x in 0..8 {
                rgb.extend_from_slice(&fill(x, y));
            }
        }
        let png = encode_rgb_png(8, 8, &rgb).expect("png");
        json!(encode_base64(&png))
    }

    #[test]
    fn base64_round_trips_every_short_length() {
        for n in 0..8 {
            let data: Vec<u8> = (0..n).map(|i| i * 17).collect();
            let text = encode_base64(&data);
            assert_eq!(decode_base64(&text).expect("decodes"), data, "len {n}");
        }
        assert!(decode_base64("****").is_err());
        assert!(decode_base64("abc").is_err());
    }

    #[test]
    fn a_region_with_differing_pixels_passes_and_a_blank_frame_fails() {
        let text = frame(|x, y| {
            if x < 4 && y < 4 {
                [240, 240, 240]
            } else {
                [0, 0, 0]
            }
        });
        let blank = frame(|_, _| [0, 0, 0]);
        let outside = frame(|x, y| {
            if x >= 4 && y >= 4 {
                [240, 240, 240]
            } else {
                [0, 0, 0]
            }
        });
        let (pass, detail) = judge_pixels(&rect_norm(), [0, 0, 0], 8, 0.01, &text);
        assert!(pass, "{detail}");
        let (pass, detail) = judge_pixels(&rect_norm(), [0, 0, 0], 8, 0.01, &blank);
        assert!(!pass, "a blank frame fails: {detail}");
        let (pass, detail) = judge_pixels(&rect_norm(), [0, 0, 0], 8, 0.01, &outside);
        assert!(!pass, "pixels outside the region fail: {detail}");
        let wrapped = json!({"png_base64": text.as_str().expect("the fixture is a string")});
        assert!(judge_pixels(&rect_norm(), [0, 0, 0], 8, 0.01, &wrapped).0);
    }

    #[test]
    fn pixel_region_numbers_are_checked() {
        assert!(validate_pixel_predicate(&rect_norm(), 0.01).is_ok());
        assert!(validate_pixel_predicate(&rect_norm(), 1.5).is_err());
        let both = PixelRect {
            normalized: Some([0.0, 0.0, 0.5, 0.5]),
            pixels: Some([0, 0, 1, 1]),
        };
        assert!(validate_pixel_predicate(&both, 0.1).is_err());
        let empty = PixelRect {
            normalized: None,
            pixels: None,
        };
        assert!(validate_pixel_predicate(&empty, 0.1).is_err());
    }

    #[test]
    fn token_zero_is_refused_and_error_zero_is_kept() {
        let mut outcome = TaskOutcome::default();
        assert!(apply_task_cost(&mut outcome, Some(0), None, None).is_err());
        assert!(outcome.tokens_in.is_none());
        apply_task_cost(&mut outcome, Some(12), Some(4), Some(0)).expect("counts");
        assert_eq!(outcome.tokens_in, Some(12));
        assert_eq!(outcome.tokens_out, Some(4));
        assert_eq!(outcome.errors, Some(0));
        assert!(reject_zero_tokens(None, None).is_ok());
    }

    #[test]
    fn a_soft_budget_is_listed_and_does_not_fail_the_task() {
        let mut outcome = TaskOutcome {
            pass: true,
            wall_ms: Some(200_000),
            ..TaskOutcome::default()
        };
        note_time_budget(&mut outcome, Some(120));
        assert!(outcome.pass);
        let note = outcome.time_note.as_deref().expect("a note").to_string();
        assert!(note.contains("listed, not a failure"), "{note}");
        note_time_budget(&mut outcome, Some(300));
        assert!(outcome.time_note.is_none(), "200 s is inside 300 s");
        assert_eq!(wall_between(1_000, 1_500), Some(500));
        assert_eq!(wall_between(1_500, 1_000), None);
    }

    #[test]
    fn a_sum_is_absent_when_any_task_omits_the_count() {
        assert_eq!(sum_reported([Some(1), Some(2)]), Some(3));
        assert_eq!(sum_reported([Some(1), None]), None);
        assert_eq!(sum_reported(std::iter::empty()), None);
        assert_eq!(sum_reported([Some(0), Some(0)]), Some(0));
    }

    #[test]
    fn tool_list_modes_are_full_compact_or_named_sets() {
        assert!(validate_tool_list("full").is_ok());
        assert!(validate_tool_list("compact").is_ok());
        assert!(validate_tool_list("toolsets:scene,ui-edit").is_ok());
        assert!(validate_tool_list("toolsets:").is_err());
        assert!(validate_tool_list("toolsets:a,,b").is_err());
        assert!(validate_tool_list("everything").is_err());
    }

    fn score_file(feature_rate: f64, calls: &[usize]) -> String {
        let tasks: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(i, n)| {
                json!({
                    "id": format!("t{i}"),
                    "title": "T",
                    "pass": true,
                    "oracle_calls": n,
                    "call_budget": 8,
                    "checks": [],
                    "kind": "feature"
                })
            })
            .collect();
        let report = json!({
            "format_version": 2,
            "mode": "model",
            "tasks": tasks,
            "passed": calls.len(),
            "total": calls.len(),
            "success_rate": feature_rate,
            "model": "stub-model",
            "tool_list": "full",
            "feature_rate": feature_rate,
            "feature_passed": 1,
            "feature_total": 1,
            "capstone_rate": 1.0,
            "capstone_passed": 1,
            "capstone_total": 1,
            "regia_version": "0.1.28"
        });
        serde_json::to_string(&report).expect("json")
    }

    #[test]
    fn trend_prints_three_rows_and_flags_a_planted_drop() {
        let dir = regia_test_utils::unique_temp_dir("agent-bench-trend");
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bench/agent_scores/2026-12-02-claude-opus-5-5.json");
        std::fs::write(
            dir.join("2026-12-02-claude-opus-5-5.json"),
            std::fs::read(&shipped).expect("shipped score"),
        )
        .expect("copy");
        std::fs::write(dir.join("2026-12-03-stub-model.json"), score_file(0.9, &[2, 4])).expect("write");
        std::fs::write(
            dir.join("2026-12-04-stub-model.json"),
            score_file(0.4, &[1, 3, 9]),
        )
        .expect("write");
        let rows = load_trend(&dir).expect("trend");
        assert_eq!(
            rows.len(),
            3,
            "{:?}",
            rows.iter().map(|r| &r.file).collect::<Vec<_>>()
        );
        assert!(
            (rows[0].feature_rate - 0.6).abs() < 1e-9,
            "{}",
            rows[0].feature_rate
        );
        assert!(rows[0].tool_list.is_empty(), "a v1 record has no tool list");
        assert!(rows[0].regia_version.is_empty());
        assert!(!rows[0].flagged_drop, "an empty tool list is not compared");
        assert!(!rows[1].flagged_drop);
        assert!(
            rows[2].flagged_drop,
            "0.4 after 0.9 on the same model and tool list"
        );
        assert!((rows[1].median_calls - 3.0).abs() < 1e-9);
        assert!((rows[2].median_calls - 3.0).abs() < 1e-9);
        let table = trend_table(&rows);
        assert!(table.contains("DROP"), "{table}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shipped_score_is_one_trend_row_without_a_drop() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bench/agent_scores");
        let rows = load_trend(&dir).expect("trend");
        assert_eq!(rows.len(), 1);
        assert!((rows[0].feature_rate - 0.6).abs() < 1e-9);
        assert!(rows[0].tool_list.is_empty());
        assert!(!rows[0].flagged_drop);
        assert!(rows[0].capstone_rate.is_none());
    }
}
