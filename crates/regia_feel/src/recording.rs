// SPDX-License-Identifier: MPL-2.0
//! The `.feelrec` v1 recording (`docs/formats/feel-recording-v1.md`): a header, `meta` lines,
//! `channel` lines and one `row` line per tick, all UTF-8 text.
//!
//! The format is text so a game in any language can write it with a print statement, and so a diff
//! of two recordings is readable. Numbers are written with Rust's shortest round-trip form (`{}`),
//! which reads back to the same bits, so parse → write → parse is byte-stable.

use std::io::Write;

use crate::error::FeelError;

/// The format name in the format registry (`cargo xtask check-formats`).
pub const FEEL_RECORDING_FORMAT: &str = "feel-recording";
/// The recording version this build reads and writes.
pub const FEEL_RECORDING_FORMAT_VERSION: u32 = 1;
/// The first word of the header line (`regia-feel 1`).
pub const FEEL_RECORDING_MAGIC: &str = "regia-feel";
/// Most channels one recording may carry.
pub const MAX_CHANNELS: usize = 256;
/// Most rows one recording may carry.
pub const MAX_ROWS: usize = 10_000_000;
/// Longest line, in bytes, without its line ending.
pub const MAX_LINE_BYTES: usize = 1 << 20;
/// The `meta` keys every recording carries.
pub const REQUIRED_META: [&str; 4] = ["game", "scenario", "build", "tick_hz"];

/// Longest channel name or meta key, in bytes.
const MAX_NAME_BYTES: usize = 64;

/// The unit of a channel. The list is closed so two recordings of the same channel cannot disagree
/// on spelling, and a comparison refuses a unit mismatch instead of comparing metres to seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unit {
    /// Seconds, `s`.
    Seconds,
    /// Metres, `m`.
    Meters,
    /// Metres per second, `m/s`.
    MetersPerSecond,
    /// Metres per second squared, `m/s2`.
    MetersPerSecond2,
    /// Radians, `rad`.
    Radians,
    /// Radians per second, `rad/s`.
    RadiansPerSecond,
    /// Newtons, `N`.
    Newtons,
    /// Dimensionless (a ratio, a normalized input, a count), `1`.
    One,
}

impl Unit {
    /// Every unit, in the order the format document lists them.
    pub const ALL: [Unit; 8] = [
        Unit::Seconds,
        Unit::Meters,
        Unit::MetersPerSecond,
        Unit::MetersPerSecond2,
        Unit::Radians,
        Unit::RadiansPerSecond,
        Unit::Newtons,
        Unit::One,
    ];

    /// The spelling in a `channel` line.
    pub fn as_str(self) -> &'static str {
        match self {
            Unit::Seconds => "s",
            Unit::Meters => "m",
            Unit::MetersPerSecond => "m/s",
            Unit::MetersPerSecond2 => "m/s2",
            Unit::Radians => "rad",
            Unit::RadiansPerSecond => "rad/s",
            Unit::Newtons => "N",
            Unit::One => "1",
        }
    }

    /// The unit spelled `text`, or `None` for anything outside the closed list.
    pub fn parse(text: &str) -> Option<Unit> {
        Unit::ALL.into_iter().find(|u| u.as_str() == text)
    }
}

/// One recorded signal: a name unique in the recording and its unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    /// 1 to 64 bytes of `A-Z a-z 0-9 _ . -`.
    pub name: String,
    /// The unit every value of the channel is in.
    pub unit: Unit,
}

impl Channel {
    /// A channel named `name` in `unit`. The name is checked when the recording is finished or written.
    pub fn new(name: impl Into<String>, unit: Unit) -> Self {
        Self {
            name: name.into(),
            unit,
        }
    }
}

/// One tick: its time and one value per channel, in channel order.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// Seconds from any origin the game picks; strictly increasing down the recording.
    pub t: f64,
    /// One finite value per channel.
    pub values: Vec<f64>,
}

/// A parsed or recorded `.feelrec`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Recording {
    /// `meta` key/value pairs in file order; keys are unique and [`REQUIRED_META`] are present.
    pub meta: Vec<(String, String)>,
    /// The channels, in column order.
    pub channels: Vec<Channel>,
    /// The rows, in increasing `t`.
    pub rows: Vec<Row>,
}

impl Recording {
    /// Parses a `.feelrec` text.
    ///
    /// # Errors
    ///
    /// [`FeelError::RecordingVersion`] for a header naming another version, and
    /// [`FeelError::Recording`] (with the 1-based line) for anything else: a line out of order, an
    /// unknown unit, a duplicate name, a non-finite number, a time that does not increase, a wrong
    /// column count, a limit exceeded or a missing required `meta` key.
    pub fn parse(text: &str) -> Result<Self, FeelError> {
        let mut rec = Recording::default();
        let mut stage = Stage::Header;
        let body = text.strip_suffix('\n').unwrap_or(text);
        if body.is_empty() {
            return Err(at(1, "empty text; the first line must be `regia-feel 1`"));
        }
        let mut last_line = 0;
        for (index, raw) in body.split('\n').enumerate() {
            let line_no = index + 1;
            last_line = line_no;
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if line.len() > MAX_LINE_BYTES {
                return Err(at(
                    line_no,
                    format!("line is {} bytes, at most {MAX_LINE_BYTES}", line.len()),
                ));
            }
            if line.is_empty() {
                return Err(at(line_no, "blank line"));
            }
            if stage == Stage::Header {
                parse_header(line, line_no)?;
                stage = Stage::Meta;
                continue;
            }
            let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
            match word {
                "meta" if stage == Stage::Meta => {
                    let (key, value) = rest
                        .split_once('=')
                        .ok_or_else(|| at(line_no, "a meta line is `meta <key>=<value>`"))?;
                    check_meta(&rec.meta, key, value).map_err(|e| at(line_no, e))?;
                    rec.meta.push((key.to_string(), value.to_string()));
                }
                "channel" if stage != Stage::Rows => {
                    stage = Stage::Channels;
                    let mut parts = rest.split_ascii_whitespace();
                    let (Some(name), Some(unit), None) = (parts.next(), parts.next(), parts.next()) else {
                        return Err(at(line_no, "a channel line is `channel <name> <unit>`"));
                    };
                    let unit = Unit::parse(unit).ok_or_else(|| {
                        at(
                            line_no,
                            format!("unknown unit {unit:?}; the units are {}", unit_list()),
                        )
                    })?;
                    if rec.channels.len() == MAX_CHANNELS {
                        return Err(at(line_no, format!("more than {MAX_CHANNELS} channels")));
                    }
                    check_channel(&rec.channels, name).map_err(|e| at(line_no, e))?;
                    rec.channels.push(Channel::new(name, unit));
                }
                "row" if stage != Stage::Meta => {
                    if stage == Stage::Channels {
                        check_required_meta(&rec.meta).map_err(|e| at(line_no, e))?;
                    }
                    stage = Stage::Rows;
                    if rec.rows.len() == MAX_ROWS {
                        return Err(at(line_no, format!("more than {MAX_ROWS} rows")));
                    }
                    let mut numbers = rest.split_ascii_whitespace();
                    let t = match numbers.next() {
                        Some(word) => parse_number(word).map_err(|e| at(line_no, format!("t: {e}")))?,
                        None => return Err(at(line_no, "a row line is `row <t> <value>...`")),
                    };
                    let mut values = Vec::with_capacity(rec.channels.len());
                    for word in numbers {
                        if values.len() == rec.channels.len() {
                            return Err(at(
                                line_no,
                                format!("more than {} values (one per channel)", rec.channels.len()),
                            ));
                        }
                        let channel = &rec.channels[values.len()].name;
                        values.push(parse_number(word).map_err(|e| at(line_no, format!("{channel}: {e}")))?);
                    }
                    let row = Row { t, values };
                    check_row(&rec.channels, rec.rows.last().map(|r| r.t), &row)
                        .map_err(|e| at(line_no, e))?;
                    rec.rows.push(row);
                }
                "meta" | "channel" | "row" => {
                    return Err(at(
                        line_no,
                        format!(
                            "`{word}` line out of order; the order is the header, meta, channel, row lines"
                        ),
                    ));
                }
                other => {
                    return Err(at(
                        line_no,
                        format!("unknown line kind {other:?}; expected meta, channel or row"),
                    ));
                }
            }
        }
        match stage {
            Stage::Header | Stage::Meta => Err(at(last_line, "a recording has at least one channel line")),
            Stage::Channels => {
                check_required_meta(&rec.meta).map_err(|e| at(last_line, e))?;
                Ok(rec)
            }
            Stage::Rows => Ok(rec),
        }
    }

    /// Checks everything [`Recording::parse`] checks, for a recording built in memory.
    ///
    /// # Errors
    ///
    /// [`FeelError::Recording`] with line 0 and the reason.
    pub fn validate(&self) -> Result<(), FeelError> {
        let whole = |reason: String| FeelError::Recording { line: 0, reason };
        let mut seen_meta: Vec<(String, String)> = Vec::with_capacity(self.meta.len());
        for (key, value) in &self.meta {
            check_meta(&seen_meta, key, value).map_err(whole)?;
            seen_meta.push((key.clone(), value.clone()));
        }
        check_required_meta(&self.meta).map_err(whole)?;
        if self.channels.is_empty() {
            return Err(whole("a recording has at least one channel".into()));
        }
        if self.channels.len() > MAX_CHANNELS {
            return Err(whole(format!(
                "{} channels, at most {MAX_CHANNELS}",
                self.channels.len()
            )));
        }
        for (i, channel) in self.channels.iter().enumerate() {
            check_channel(&self.channels[..i], &channel.name).map_err(whole)?;
        }
        if self.rows.len() > MAX_ROWS {
            return Err(whole(format!("{} rows, at most {MAX_ROWS}", self.rows.len())));
        }
        let mut previous_t = None;
        for (i, row) in self.rows.iter().enumerate() {
            check_row(&self.channels, previous_t, row).map_err(|e| whole(format!("row {i}: {e}")))?;
            previous_t = Some(row.t);
        }
        Ok(())
    }

    /// Writes the canonical text: `\n` line endings, single spaces, numbers in shortest round-trip form.
    ///
    /// # Errors
    ///
    /// [`FeelError::Recording`] when the recording does not validate, [`FeelError::Io`] when `out` fails.
    pub fn write(&self, out: &mut impl Write) -> Result<(), FeelError> {
        self.validate()?;
        let io = |e: std::io::Error| FeelError::Io(e.to_string());
        let mut line = String::new();
        line.push_str(FEEL_RECORDING_MAGIC);
        line.push(' ');
        line.push_str(&FEEL_RECORDING_FORMAT_VERSION.to_string());
        line.push('\n');
        for (key, value) in &self.meta {
            line.push_str("meta ");
            line.push_str(key);
            line.push('=');
            line.push_str(value);
            line.push('\n');
        }
        for channel in &self.channels {
            line.push_str("channel ");
            line.push_str(&channel.name);
            line.push(' ');
            line.push_str(channel.unit.as_str());
            line.push('\n');
        }
        out.write_all(line.as_bytes()).map_err(io)?;
        for row in &self.rows {
            line.clear();
            line.push_str("row ");
            push_number(&mut line, row.t);
            for v in &row.values {
                line.push(' ');
                push_number(&mut line, *v);
            }
            line.push('\n');
            out.write_all(line.as_bytes()).map_err(io)?;
        }
        Ok(())
    }

    /// The canonical text as a string.
    ///
    /// # Errors
    ///
    /// As [`Recording::write`].
    pub fn to_text(&self) -> Result<String, FeelError> {
        let mut out = Vec::new();
        self.write(&mut out)?;
        String::from_utf8(out).map_err(|e| FeelError::Io(e.to_string()))
    }

    /// The value of `meta` key `key`.
    pub fn meta_value(&self, key: &str) -> Option<&str> {
        self.meta.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The `tick_hz` meta value as a number.
    ///
    /// # Errors
    ///
    /// [`FeelError::Recording`] when the key is missing or not a positive finite number.
    pub fn tick_hz(&self) -> Result<f64, FeelError> {
        let text = self.meta_value("tick_hz").ok_or_else(|| FeelError::Recording {
            line: 0,
            reason: "missing meta key tick_hz".into(),
        })?;
        parse_tick_hz(text).map_err(|reason| FeelError::Recording { line: 0, reason })
    }

    /// The column index of the channel named `name`.
    pub fn channel_index(&self, name: &str) -> Option<usize> {
        self.channels.iter().position(|c| c.name == name)
    }

    /// The channel named `name`.
    pub fn channel(&self, name: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.name == name)
    }

    /// The time column.
    pub fn times(&self) -> Vec<f64> {
        self.rows.iter().map(|r| r.t).collect()
    }

    /// Column `index` (a value per row), or `None` when there is no such column.
    pub fn column(&self, index: usize) -> Option<Vec<f64>> {
        if index >= self.channels.len() {
            return None;
        }
        self.rows.iter().map(|r| r.values.get(index).copied()).collect()
    }
}

/// Builds a [`Recording`] one tick at a time, checking each row as it arrives.
#[derive(Debug, Clone)]
pub struct Recorder {
    rec: Recording,
}

impl Recorder {
    /// A recorder for `channels`, in column order. Names and the channel count are checked by
    /// [`Recorder::finish`].
    pub fn new(channels: Vec<Channel>) -> Self {
        Self {
            rec: Recording {
                meta: Vec::new(),
                channels,
                rows: Vec::new(),
            },
        }
    }

    /// Adds `meta` key `key` with `value`.
    ///
    /// # Errors
    ///
    /// [`FeelError::Record`] for an invalid or duplicate key or a value with a control character.
    pub fn meta(&mut self, key: &str, value: &str) -> Result<&mut Self, FeelError> {
        check_meta(&self.rec.meta, key, value).map_err(|reason| FeelError::Record {
            row: self.rec.rows.len(),
            reason,
        })?;
        self.rec.meta.push((key.to_string(), value.to_string()));
        Ok(self)
    }

    /// Appends the tick at time `t` with one value per channel.
    ///
    /// # Errors
    ///
    /// [`FeelError::Record`] when `values` has the wrong length, a number is not finite, `t` does not
    /// increase, or the recording already holds [`MAX_ROWS`] rows.
    pub fn push(&mut self, t: f64, values: &[f64]) -> Result<&mut Self, FeelError> {
        let row_index = self.rec.rows.len();
        if row_index == MAX_ROWS {
            return Err(FeelError::Record {
                row: row_index,
                reason: format!("more than {MAX_ROWS} rows"),
            });
        }
        let row = Row {
            t,
            values: values.to_vec(),
        };
        check_row(&self.rec.channels, self.rec.rows.last().map(|r| r.t), &row).map_err(|reason| {
            FeelError::Record {
                row: row_index,
                reason,
            }
        })?;
        self.rec.rows.push(row);
        Ok(self)
    }

    /// Rows pushed so far.
    pub fn len(&self) -> usize {
        self.rec.rows.len()
    }

    /// True before the first [`Recorder::push`].
    pub fn is_empty(&self) -> bool {
        self.rec.rows.is_empty()
    }

    /// The finished recording.
    ///
    /// # Errors
    ///
    /// [`FeelError::Recording`] when the channels or meta do not validate (a bad or duplicate channel
    /// name, no channel, a missing required key).
    pub fn finish(self) -> Result<Recording, FeelError> {
        self.rec.validate()?;
        Ok(self.rec)
    }
}

/// Which lines may come next while parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Header,
    Meta,
    Channels,
    Rows,
}

fn at(line: usize, reason: impl Into<String>) -> FeelError {
    FeelError::Recording {
        line,
        reason: reason.into(),
    }
}

fn unit_list() -> String {
    Unit::ALL.iter().map(|u| u.as_str()).collect::<Vec<_>>().join(" ")
}

fn parse_header(line: &str, line_no: usize) -> Result<(), FeelError> {
    let mut words = line.split(' ');
    match (words.next(), words.next(), words.next()) {
        (Some(FEEL_RECORDING_MAGIC), Some(version), None) => {
            if version == FEEL_RECORDING_FORMAT_VERSION.to_string() {
                Ok(())
            } else {
                Err(FeelError::RecordingVersion {
                    found: version.chars().take(32).collect(),
                })
            }
        }
        _ => Err(at(line_no, "the first line must be `regia-feel 1`")),
    }
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-'
}

/// Checks a channel name or meta key: 1 to 64 bytes of `A-Z a-z 0-9 _ . -`.
pub(crate) fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(format!("{what} {name:?} must be 1 to {MAX_NAME_BYTES} bytes"));
    }
    if !name.bytes().all(is_name_byte) {
        return Err(format!("{what} {name:?} may only hold A-Z a-z 0-9 _ . -"));
    }
    Ok(())
}

fn check_channel(earlier: &[Channel], name: &str) -> Result<(), String> {
    check_name("channel name", name)?;
    if earlier.iter().any(|c| c.name == name) {
        return Err(format!("channel {name:?} appears twice"));
    }
    Ok(())
}

fn check_meta(earlier: &[(String, String)], key: &str, value: &str) -> Result<(), String> {
    check_name("meta key", key)?;
    if earlier.iter().any(|(k, _)| k == key) {
        return Err(format!("meta key {key:?} appears twice"));
    }
    if value.len() > MAX_LINE_BYTES - "meta =".len() - key.len() {
        return Err(format!("meta {key} value is longer than a line may be"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("meta {key} value holds a control character"));
    }
    if REQUIRED_META.contains(&key) && value.is_empty() {
        return Err(format!("meta {key} is empty"));
    }
    if key == "tick_hz" {
        parse_tick_hz(value)?;
    }
    Ok(())
}

fn check_required_meta(meta: &[(String, String)]) -> Result<(), String> {
    for key in REQUIRED_META {
        if !meta.iter().any(|(k, _)| k == key) {
            return Err(format!(
                "missing meta key {key} (required: {})",
                REQUIRED_META.join(", ")
            ));
        }
    }
    Ok(())
}

fn parse_tick_hz(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(hz) if hz.is_finite() && hz > 0.0 => Ok(hz),
        _ => Err(format!("meta tick_hz {text:?} is not a positive finite number")),
    }
}

/// Checks `row` against the channel list and the previous row's time.
fn check_row(channels: &[Channel], previous_t: Option<f64>, row: &Row) -> Result<(), String> {
    if row.values.len() != channels.len() {
        return Err(format!(
            "{} values, expected {} (one per channel)",
            row.values.len(),
            channels.len()
        ));
    }
    if !row.t.is_finite() {
        return Err(format!("t {} is not finite", row.t));
    }
    if let Some((i, v)) = row.values.iter().enumerate().find(|(_, v)| !v.is_finite()) {
        let name = channels.get(i).map_or("?", |c| c.name.as_str());
        return Err(format!("{name} value {v} is not finite"));
    }
    if let Some(previous) = previous_t
        && row.t <= previous
    {
        return Err(format!(
            "t {} does not increase (previous row t {previous})",
            row.t
        ));
    }
    Ok(())
}

fn parse_number(word: &str) -> Result<f64, String> {
    match word.parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v),
        Ok(_) => Err(format!("{word:?} is not finite")),
        Err(_) => Err(format!("{word:?} is not a number")),
    }
}

/// Appends `v` in Rust's shortest round-trip decimal form (never an exponent), which parses back to
/// the same bits.
pub(crate) fn push_number(out: &mut String, v: f64) {
    use std::fmt::Write as _;
    // Writing to a String cannot fail.
    let _ = write!(out, "{v}");
}

/// The format fingerprint for the format registry: what a v1 reader accepts. A change to the format
/// changes this text, and `cargo xtask check-formats` then asks for a version bump.
pub fn feel_recording_schema_fingerprint() -> String {
    format!(
        "{FEEL_RECORDING_FORMAT} v{FEEL_RECORDING_FORMAT_VERSION}: utf-8 lines; header `{FEEL_RECORDING_MAGIC} \
         {FEEL_RECORDING_FORMAT_VERSION}`; then `meta <key>=<value>` (unique keys, required {}; tick_hz positive \
         finite); then `channel <name> <unit>` (1..={MAX_CHANNELS}, unique names of 1..={MAX_NAME_BYTES} bytes \
         A-Za-z0-9_.-; units {}); then `row <t> <value>...` (one finite f64 per channel, t finite and strictly \
         increasing, at most {MAX_ROWS} rows); f64 written in shortest round-trip decimal; lines at most \
         {MAX_LINE_BYTES} bytes; no blank lines",
        REQUIRED_META.join(","),
        unit_list(),
    )
}

/// Earlier recording versions this build migrates: none, v1 is the first.
pub fn feel_recording_migration_sources() -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const CANONICAL: &str = "regia-feel 1\n\
        meta game=partner-game\n\
        meta scenario=hover-accel\n\
        meta build=a1\n\
        meta tick_hz=60\n\
        meta note=free text, with spaces\n\
        channel speed m/s\n\
        channel yaw_rate rad/s\n\
        row 0 0 0\n\
        row 0.016666666666666666 0.5 -0.25\n\
        row 0.03333333333333333 1.25 -0.5\n";

    fn err_line(result: Result<Recording, FeelError>) -> (usize, String) {
        match result {
            Err(FeelError::Recording { line, reason }) => (line, reason),
            other => panic!("expected a recording error, got {other:?}"),
        }
    }

    #[test]
    fn canonical_text_round_trips_byte_for_byte() {
        let rec = Recording::parse(CANONICAL).unwrap();
        assert_eq!(rec.channels.len(), 2);
        assert_eq!(rec.rows.len(), 3);
        assert_eq!(rec.meta_value("note"), Some("free text, with spaces"));
        assert_eq!(rec.tick_hz().unwrap(), 60.0);
        assert_eq!(rec.to_text().unwrap(), CANONICAL);
    }

    #[test]
    fn crlf_and_missing_final_newline_read_and_write_canonical() {
        let crlf = CANONICAL.replace('\n', "\r\n");
        assert_eq!(Recording::parse(&crlf).unwrap().to_text().unwrap(), CANONICAL);
        let bare = CANONICAL.trim_end_matches('\n');
        assert_eq!(Recording::parse(bare).unwrap().to_text().unwrap(), CANONICAL);
    }

    #[test]
    fn unknown_version_is_refused() {
        let text = CANONICAL.replacen("regia-feel 1", "regia-feel 2", 1);
        assert_eq!(
            Recording::parse(&text),
            Err(FeelError::RecordingVersion { found: "2".into() })
        );
        assert_eq!(
            Recording::parse(&text).unwrap_err().code(),
            "feel_recording_version"
        );
    }

    #[test]
    fn errors_name_the_line() {
        let (line, reason) = err_line(Recording::parse(
            &CANONICAL.replace("row 0.03333333333333333", "row 0.01"),
        ));
        assert_eq!(line, 11);
        assert!(reason.contains("does not increase"), "{reason}");

        let (line, reason) = err_line(Recording::parse(&CANONICAL.replace("rad/s", "deg/s")));
        assert_eq!(line, 8);
        assert!(reason.contains("unknown unit"), "{reason}");

        let (line, reason) = err_line(Recording::parse(&CANONICAL.replace("row 0 0 0", "row 0 nan 0")));
        assert_eq!(line, 9);
        assert!(reason.contains("not finite"), "{reason}");

        let (line, _) = err_line(Recording::parse(&CANONICAL.replace("row 0 0 0", "row 0 0")));
        assert_eq!(line, 9);

        let (line, _) = err_line(Recording::parse(&CANONICAL.replace("row 0 0 0", "row 0 0 0 0")));
        assert_eq!(line, 9);

        let (line, reason) = err_line(Recording::parse(&CANONICAL.replace("meta build=a1\n", "")));
        assert_eq!(line, 8);
        assert!(reason.contains("build"), "{reason}");

        let (line, reason) = err_line(Recording::parse(&CANONICAL.replace("meta note", "meta game")));
        assert_eq!(line, 6);
        assert!(reason.contains("twice"), "{reason}");

        let (line, reason) = err_line(Recording::parse(
            &CANONICAL.replace("channel yaw_rate", "channel speed"),
        ));
        assert_eq!(line, 8);
        assert!(reason.contains("twice"), "{reason}");

        let (line, reason) = err_line(Recording::parse(&format!("{CANONICAL}meta late=1\n")));
        assert_eq!(line, 12);
        assert!(reason.contains("out of order"), "{reason}");

        let (line, _) = err_line(Recording::parse(
            &CANONICAL.replace("meta tick_hz=60", "meta tick_hz=0"),
        ));
        assert_eq!(line, 5);

        let (line, reason) = err_line(Recording::parse(
            &CANONICAL.replace("\nchannel speed", "\n\nchannel speed"),
        ));
        assert_eq!(line, 7);
        assert!(reason.contains("blank"), "{reason}");

        let (line, _) = err_line(Recording::parse("not a recording\n"));
        assert_eq!(line, 1);
        let (line, _) = err_line(Recording::parse(""));
        assert_eq!(line, 1);
    }

    #[test]
    fn no_channel_is_refused() {
        let text = "regia-feel 1\nmeta game=g\nmeta scenario=s\nmeta build=b\nmeta tick_hz=60\n";
        let (line, reason) = err_line(Recording::parse(text));
        assert_eq!(line, 5);
        assert!(reason.contains("channel"), "{reason}");
    }

    #[test]
    fn channel_limit_is_enforced() {
        let mut text =
            String::from("regia-feel 1\nmeta game=g\nmeta scenario=s\nmeta build=b\nmeta tick_hz=60\n");
        for i in 0..=MAX_CHANNELS {
            text.push_str(&format!("channel c{i} 1\n"));
        }
        let (line, reason) = err_line(Recording::parse(&text));
        assert_eq!(line, 5 + MAX_CHANNELS + 1);
        assert!(reason.contains("256"), "{reason}");
    }

    #[test]
    fn overlong_line_is_refused() {
        let text = CANONICAL.replace("free text, with spaces", &"x".repeat(MAX_LINE_BYTES));
        let (line, reason) = err_line(Recording::parse(&text));
        assert_eq!(line, 6);
        assert!(reason.contains("bytes"), "{reason}");
    }

    #[test]
    fn recorder_checks_each_row() {
        let mut rec = Recorder::new(vec![Channel::new("speed", Unit::MetersPerSecond)]);
        assert!(rec.is_empty());
        rec.push(0.0, &[1.0]).unwrap();
        assert!(matches!(
            rec.push(0.0, &[1.0]),
            Err(FeelError::Record { row: 1, .. })
        ));
        assert!(matches!(
            rec.push(1.0, &[1.0, 2.0]),
            Err(FeelError::Record { row: 1, .. })
        ));
        assert!(matches!(
            rec.push(1.0, &[f64::INFINITY]),
            Err(FeelError::Record { row: 1, .. })
        ));
        assert!(matches!(
            rec.push(f64::NAN, &[1.0]),
            Err(FeelError::Record { row: 1, .. })
        ));
        assert_eq!(rec.len(), 1);
        assert!(matches!(rec.meta("bad key", "x"), Err(FeelError::Record { .. })));
        assert!(matches!(rec.meta("note", "a\nb"), Err(FeelError::Record { .. })));
        // Required meta is missing.
        assert!(matches!(
            rec.clone().finish(),
            Err(FeelError::Recording { line: 0, .. })
        ));
        rec.meta("game", "partner-game").unwrap();
        rec.meta("scenario", "car-skidpad").unwrap();
        rec.meta("build", "b2").unwrap();
        rec.meta("tick_hz", "120").unwrap();
        assert!(matches!(rec.meta("game", "again"), Err(FeelError::Record { .. })));
        let done = rec.finish().unwrap();
        assert_eq!(done.rows.len(), 1);
    }

    #[test]
    fn recorder_refuses_bad_channel_names_at_finish() {
        let mut rec = Recorder::new(vec![Channel::new("has space", Unit::One)]);
        rec.meta("game", "g")
            .unwrap()
            .meta("scenario", "s")
            .unwrap()
            .meta("build", "b")
            .unwrap();
        rec.meta("tick_hz", "60").unwrap();
        assert!(rec.finish().is_err());
        let mut rec = Recorder::new(vec![Channel::new("a", Unit::One), Channel::new("a", Unit::One)]);
        rec.meta("game", "g")
            .unwrap()
            .meta("scenario", "s")
            .unwrap()
            .meta("build", "b")
            .unwrap();
        rec.meta("tick_hz", "60").unwrap();
        assert!(rec.finish().is_err());
    }

    #[test]
    fn awkward_numbers_keep_their_bits() {
        let values = [
            0.1,
            1.0 / 3.0,
            -0.0,
            1e-300,
            1e300,
            f64::MIN_POSITIVE,
            5e-324,
            f64::MAX,
            -f64::MAX,
            123_456_789.012_345_68,
        ];
        let channels = (0..values.len())
            .map(|i| Channel::new(format!("c{i}"), Unit::One))
            .collect();
        let mut rec = Recorder::new(channels);
        rec.meta("game", "g")
            .unwrap()
            .meta("scenario", "s")
            .unwrap()
            .meta("build", "b")
            .unwrap();
        rec.meta("tick_hz", "59.94").unwrap();
        rec.push(-1.5, &values).unwrap();
        rec.push(0.1 + 0.2, &values).unwrap();
        let rec = rec.finish().unwrap();
        let text = rec.to_text().unwrap();
        let back = Recording::parse(&text).unwrap();
        for (a, b) in rec.rows.iter().zip(&back.rows) {
            assert_eq!(a.t.to_bits(), b.t.to_bits());
            for (x, y) in a.values.iter().zip(&b.values) {
                assert_eq!(x.to_bits(), y.to_bits(), "{x} vs {y}");
            }
        }
        assert_eq!(back.to_text().unwrap(), text);
    }

    #[test]
    fn exponent_input_is_read_and_written_plain() {
        let text = CANONICAL.replace("row 0 0 0", "row 0 1e-3 2E2");
        let rec = Recording::parse(&text).unwrap();
        assert_eq!(rec.rows[0].values, vec![0.001, 200.0]);
        assert!(rec.to_text().unwrap().contains("row 0 0.001 200\n"));
    }

    #[test]
    fn columns_and_lookups() {
        let rec = Recording::parse(CANONICAL).unwrap();
        assert_eq!(rec.channel_index("yaw_rate"), Some(1));
        assert_eq!(rec.channel("speed").map(|c| c.unit), Some(Unit::MetersPerSecond));
        assert_eq!(rec.column(0), Some(vec![0.0, 0.5, 1.25]));
        assert_eq!(rec.column(2), None);
        assert_eq!(rec.times().len(), 3);
    }

    #[test]
    fn unit_spellings_round_trip() {
        for unit in Unit::ALL {
            assert_eq!(Unit::parse(unit.as_str()), Some(unit));
        }
        assert_eq!(Unit::parse("deg"), None);
    }
}
