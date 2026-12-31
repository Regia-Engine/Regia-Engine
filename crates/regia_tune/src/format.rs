// SPDX-License-Identifier: MPL-2.0
//! `.tune.ron` v1. A hand-written subset: one struct, sorted fields, indent 4, trailing commas.
//!
//! Numbers use Rust `Display`, which is locale-independent. A float whose display has no decimal
//! point and fits in `i64` is rewritten as an integer token. A larger integer is read back as
//! `f32`. Parsing the canonical text and writing it again is byte-identical.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::dial::{self, DialKind, DialSpec, MAX_DIALS, MAX_ID_LEN, MAX_NOTE_LEN, TuneValue};
use crate::error::{self, TuneError};

/// Registry name. The in-file marker is [`TUNE_MAGIC`].
pub const TUNE_FORMAT: &str = "tune";
/// Current file version.
pub const TUNE_FORMAT_VERSION: u32 = 1;
/// `format` field written into every file.
pub const TUNE_MAGIC: &str = "regia-tune";
/// Largest accepted file, in bytes.
pub const MAX_TUNE_BYTES: usize = 1024 * 1024;
/// Most presets in one file.
pub const MAX_PRESETS: usize = 256;
/// Longest preset name, in bytes.
pub const MAX_PRESET_NAME: usize = 64;
/// Name of the baseline preset. It is synthesized and never stored in a file.
pub const SHIPPED_BASELINE_NAME: &str = "Shipped baseline";

const MAX_STRING: usize = 1024;
const MAX_DEPTH: u32 = 8;

/// A number or switch as it appears in a file, before a [`DialSpec`] gives it a kind.
#[derive(Debug, Clone, Copy)]
pub enum FileValue {
    /// `true` or `false`.
    Bool(bool),
    /// A decimal integer that fits in `i64`.
    Int(i64),
    /// A finite `f32`. `-0.0` is stored as `+0.0`.
    Float(f32),
}

impl PartialEq for FileValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a.to_bits() == b.to_bits(),
            _ => false,
        }
    }
}

/// `game` or `user`. The shipped baseline is never stored in a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilePresetKind {
    /// Shipped with the game.
    Game,
    /// Saved by the person tuning.
    User,
}

impl FilePresetKind {
    /// `"game"` or `"user"`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::User => "user",
        }
    }

    fn parse(text: &str) -> Result<Self, TuneError> {
        match text {
            "game" => Ok(Self::Game),
            "user" => Ok(Self::User),
            _ => Err(error::format_err(format!(
                "preset kind {text:?} is not game or user"
            ))),
        }
    }
}

/// One named partial map inside a file.
#[derive(Debug, Clone, PartialEq)]
pub struct TuneFilePreset {
    /// Preset name. 1..=[`MAX_PRESET_NAME`] bytes, no control characters.
    pub name: String,
    /// Game data or a user save.
    pub kind: FilePresetKind,
    /// Short explanation. At most [`MAX_NOTE_LEN`] bytes.
    pub note: String,
    /// Dial id to raw value. Keys are sorted when the file is written.
    pub values: BTreeMap<String, FileValue>,
}

/// A parsed `.tune.ron` document.
#[derive(Debug, Clone, PartialEq)]
pub struct TuneFile {
    /// Dial id to raw value.
    pub dials: BTreeMap<String, FileValue>,
    /// Presets in file order. [`to_canonical`] sorts them.
    pub presets: Vec<TuneFilePreset>,
}

/// What a v1 reader accepts. `cargo xtask check-formats` hashes this text.
#[must_use]
pub fn tune_schema_fingerprint() -> String {
    format!(
        "{TUNE_MAGIC} v{TUNE_FORMAT_VERSION}: ron struct with format, version, \
         dials[(id, value)], presets[(name, kind, note, values[(id, value)])]; \
         kind game|user; value bool | i64 | finite f32 via Rust Display; \
         ids 1..={MAX_ID_LEN} bytes of [A-Za-z0-9_.]; note <= {MAX_NOTE_LEN}; \
         at most {MAX_DIALS} dials and {MAX_PRESETS} presets; file <= {MAX_TUNE_BYTES} bytes; \
         indent 4; trailing commas; dials sorted by id; presets sorted by kind then name"
    )
}

/// Earlier versions this build migrates. v1 is the first.
#[must_use]
pub fn tune_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Parses `text` and returns the canonical encoding.
pub fn canonical_from_text(text: &str) -> Result<String, TuneError> {
    to_canonical(&parse_tune(text)?)
}

/// Parses a v1 document. Unknown fields, comments and a second version are errors.
pub fn parse_tune(text: &str) -> Result<TuneFile, TuneError> {
    if text.len() > MAX_TUNE_BYTES {
        return Err(error::format_err("tune file is larger than 1 MiB"));
    }
    if text.as_bytes().contains(&0) {
        return Err(error::format_err("tune file contains a NUL byte"));
    }
    let mut parser = Parser {
        s: text,
        i: 0,
        depth: 0,
    };
    parser.enter()?;
    parser.expect('(')?;
    let mut format = None;
    let mut version = None;
    let mut dials = None;
    let mut presets = None;
    loop {
        parser.skip_ws();
        if parser.eat(')') {
            break;
        }
        let key = parser.parse_ident()?;
        parser.skip_ws();
        parser.expect(':')?;
        parser.skip_ws();
        match key.as_str() {
            "format" => set_once(&mut format, parser.parse_string()?, "format")?,
            "version" => set_once(&mut version, parser.parse_version()?, "version")?,
            "dials" => set_once(&mut dials, parser.parse_dials()?, "dials")?,
            "presets" => set_once(&mut presets, parser.parse_presets()?, "presets")?,
            other => return Err(error::format_err(format!("unknown field {other}"))),
        }
        parser.skip_ws();
        if parser.eat(',') {
            continue;
        }
        parser.skip_ws();
        parser.expect(')')?;
        break;
    }
    parser.leave();
    parser.skip_ws();
    if parser.i != parser.s.len() {
        return Err(error::format_err("trailing data after the tune struct"));
    }
    let format = format.ok_or_else(|| error::format_err("tune file is missing format"))?;
    if format != TUNE_MAGIC {
        return Err(error::format_err(format!(
            "format {format:?} is not {TUNE_MAGIC}"
        )));
    }
    let version = version.ok_or_else(|| error::format_err("tune file is missing version"))?;
    if version != TUNE_FORMAT_VERSION {
        return Err(error::format_err(format!(
            "tune version {version} is not {TUNE_FORMAT_VERSION}"
        )));
    }
    Ok(TuneFile {
        dials: dials.ok_or_else(|| error::format_err("tune file is missing dials"))?,
        presets: presets.ok_or_else(|| error::format_err("tune file is missing presets"))?,
    })
}

/// Writes `file` in the stable form. Save and reload of this string match byte for byte.
pub fn to_canonical(file: &TuneFile) -> Result<String, TuneError> {
    let mut out = String::new();
    out.push_str("(\n");
    writeln!(out, "    format: \"{TUNE_MAGIC}\",").map_err(|_| error::format_err("format write failed"))?;
    writeln!(out, "    version: {TUNE_FORMAT_VERSION},")
        .map_err(|_| error::format_err("format write failed"))?;
    out.push_str("    dials: [\n");
    for (id, value) in &file.dials {
        push_pair(&mut out, "        ", id, value)?;
    }
    out.push_str("    ],\n");
    out.push_str("    presets: [\n");
    let mut presets = file.presets.clone();
    presets.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    for preset in &presets {
        out.push_str("        (\n");
        out.push_str("            name: ");
        push_quoted(&mut out, &preset.name)?;
        out.push_str(",\n");
        writeln!(out, "            kind: \"{}\",", preset.kind.as_str())
            .map_err(|_| error::format_err("format write failed"))?;
        out.push_str("            note: ");
        push_quoted(&mut out, &preset.note)?;
        out.push_str(",\n");
        out.push_str("            values: [\n");
        for (id, value) in &preset.values {
            push_pair(&mut out, "                ", id, value)?;
        }
        out.push_str("            ],\n");
        out.push_str("        ),\n");
    }
    out.push_str("    ],\n");
    out.push_str(")\n");
    Ok(out)
}

fn push_pair(out: &mut String, indent: &str, id: &str, value: &FileValue) -> Result<(), TuneError> {
    out.push_str(indent);
    out.push_str("(id: ");
    push_quoted(out, id)?;
    out.push_str(", value: ");
    push_value(out, value)?;
    out.push_str("),\n");
    Ok(())
}

fn push_value(out: &mut String, value: &FileValue) -> Result<(), TuneError> {
    match value {
        FileValue::Bool(true) => out.push_str("true"),
        FileValue::Bool(false) => out.push_str("false"),
        FileValue::Int(v) => {
            write!(out, "{v}").map_err(|_| error::format_err("format write failed"))?;
        }
        FileValue::Float(v) => {
            let v = canonical_f32(*v);
            write!(out, "{v}").map_err(|_| error::format_err("format write failed"))?;
        }
    }
    Ok(())
}

fn push_quoted(out: &mut String, text: &str) -> Result<(), TuneError> {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                return Err(error::format_err("a string contains a control character"));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(())
}

fn float_token(token: &str) -> Result<FileValue, TuneError> {
    let v = token
        .parse::<f32>()
        .map_err(|_| error::format_err(format!("{token} is not a finite float")))?;
    if !v.is_finite() {
        return Err(error::format_err(format!("{token} is not finite")));
    }
    Ok(FileValue::Float(canonical_f32(v)))
}

fn canonical_f32(v: f32) -> f32 {
    if v.to_bits() == (-0.0f32).to_bits() {
        0.0
    } else {
        v
    }
}

/// Interprets a file value as the kind `spec` stores. An integer promotes to `f32` or a multiplier.
pub fn file_to_value(spec: &DialSpec, value: &FileValue) -> Result<TuneValue, TuneError> {
    let raw = match (&spec.kind, value) {
        (DialKind::Bool, FileValue::Bool(v)) => TuneValue::Bool(*v),
        (DialKind::I32, FileValue::Int(v)) => {
            let v = i32::try_from(*v).map_err(|_| error::out_of_range("value is outside i32"))?;
            TuneValue::I32(v)
        }
        (DialKind::Choice { .. }, FileValue::Int(v)) => {
            let v = u32::try_from(*v).map_err(|_| error::out_of_range("choice index is negative"))?;
            TuneValue::Choice(v)
        }
        (DialKind::F32, FileValue::Float(v)) => TuneValue::F32(*v),
        (DialKind::F32, FileValue::Int(v)) => TuneValue::F32(i64_to_f32(*v)?),
        (DialKind::Multiplier, FileValue::Float(v)) => TuneValue::Multiplier(*v),
        (DialKind::Multiplier, FileValue::Int(v)) => TuneValue::Multiplier(i64_to_f32(*v)?),
        _ => return Err(error::kind_mismatch(&spec.id)),
    };
    spec.normalize_value(raw)
}

/// Stores a live value back into a file token.
#[must_use]
pub fn value_to_file(value: &TuneValue) -> FileValue {
    match value {
        TuneValue::Bool(v) => FileValue::Bool(*v),
        TuneValue::I32(v) => FileValue::Int(i64::from(*v)),
        TuneValue::Choice(v) => FileValue::Int(i64::from(*v)),
        TuneValue::F32(v) | TuneValue::Multiplier(v) => FileValue::Float(canonical_f32(*v)),
    }
}

fn i64_to_f32(v: i64) -> Result<f32, TuneError> {
    let narrow = v as f32;
    if narrow.is_finite() {
        Ok(canonical_f32(narrow))
    } else {
        Err(error::out_of_range("value does not fit in f32"))
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, field: &str) -> Result<(), TuneError> {
    if slot.is_some() {
        return Err(error::format_err(format!("duplicate field {field}")));
    }
    *slot = Some(value);
    Ok(())
}

struct Parser<'a> {
    s: &'a str,
    i: usize,
    depth: u32,
}

impl<'a> Parser<'a> {
    fn enter(&mut self) -> Result<(), TuneError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(error::format_err("tune file is nested too deeply"))
        } else {
            Ok(())
        }
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn rest(&self) -> &'a str {
        &self.s[self.i..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.i += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while self
            .peek()
            .is_some_and(|c| c == ' ' || c == '\t' || c == '\n' || c == '\r')
        {
            self.bump();
        }
    }

    fn eat(&mut self, want: char) -> bool {
        if self.peek() == Some(want) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, want: char) -> Result<(), TuneError> {
        if self.eat(want) {
            Ok(())
        } else {
            Err(error::format_err(format!("expected {want:?} at byte {}", self.i)))
        }
    }

    fn parse_ident(&mut self) -> Result<String, TuneError> {
        let start = self.i;
        match self.peek() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                self.bump();
            }
            _ => {
                return Err(error::format_err(format!(
                    "expected a field name at byte {}",
                    self.i
                )));
            }
        }
        while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            self.bump();
        }
        if self.i - start > 64 {
            return Err(error::format_err("field name is too long"));
        }
        Ok(self.s[start..self.i].to_string())
    }

    fn parse_version(&mut self) -> Result<u32, TuneError> {
        match self.parse_file_value()? {
            FileValue::Int(v) => u32::try_from(v).map_err(|_| error::format_err("version is not 1")),
            _ => Err(error::format_err("version must be an integer")),
        }
    }

    fn parse_file_value(&mut self) -> Result<FileValue, TuneError> {
        match self.peek() {
            Some('"') => Err(error::format_err("a dial value must be a number or a bool")),
            Some(c) if c.is_ascii_alphabetic() => {
                let word = self.parse_ident()?;
                match word.as_str() {
                    "true" => Ok(FileValue::Bool(true)),
                    "false" => Ok(FileValue::Bool(false)),
                    _ => Err(error::format_err(format!("unknown value {word}"))),
                }
            }
            Some(c) if c.is_ascii_digit() || c == '-' => self.parse_number(),
            _ => Err(error::format_err(format!("expected a value at byte {}", self.i))),
        }
    }

    fn parse_number(&mut self) -> Result<FileValue, TuneError> {
        let start = self.i;
        if self.peek() == Some('-') {
            self.bump();
        }
        if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
            return Err(error::format_err("expected a number"));
        }
        self.take_digits();
        let mut is_float = false;
        if self.eat('.') {
            is_float = true;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(error::format_err("expected digits after the decimal point"));
            }
            self.take_digits();
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(error::format_err("expected digits in the exponent"));
            }
            self.take_digits();
        }
        let token = &self.s[start..self.i];
        if is_float {
            return float_token(token);
        }
        if let Ok(v) = token.parse::<i64>() {
            return Ok(FileValue::Int(v));
        }
        // Rust Display of a large f32 is an integer that does not fit in i64.
        float_token(token)
    }

    fn take_digits(&mut self) {
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
    }

    fn parse_string(&mut self) -> Result<String, TuneError> {
        self.expect('"')?;
        let mut out = String::new();
        loop {
            let Some(ch) = self.bump() else {
                return Err(error::format_err("unterminated string"));
            };
            if out.len() > MAX_STRING {
                return Err(error::format_err("string is longer than 1024 bytes"));
            }
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    let esc = self
                        .bump()
                        .ok_or_else(|| error::format_err("unterminated escape"))?;
                    let decoded = match esc {
                        '\\' => '\\',
                        '"' => '"',
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        _ => return Err(error::format_err(format!("unknown string escape \\{esc}"))),
                    };
                    out.push(decoded);
                }
                c if c.is_control() => {
                    return Err(error::format_err("a string contains a raw control character"));
                }
                c => out.push(c),
            }
        }
    }

    fn parse_dials(&mut self) -> Result<BTreeMap<String, FileValue>, TuneError> {
        self.enter()?;
        self.expect('[')?;
        let mut dials = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.eat(']') {
                break;
            }
            if dials.len() >= MAX_DIALS {
                return Err(error::out_of_range("a tune file holds at most 4096 dials"));
            }
            let (id, value) = self.parse_pair()?;
            if dials.insert(id.clone(), value).is_some() {
                return Err(error::duplicate_id(&id));
            }
            self.skip_ws();
            if self.eat(',') {
                continue;
            }
            self.skip_ws();
            self.expect(']')?;
            break;
        }
        self.leave();
        Ok(dials)
    }

    fn parse_pair(&mut self) -> Result<(String, FileValue), TuneError> {
        self.enter()?;
        self.expect('(')?;
        let mut id = None;
        let mut value = None;
        loop {
            self.skip_ws();
            if self.eat(')') {
                break;
            }
            let key = self.parse_ident()?;
            self.skip_ws();
            self.expect(':')?;
            self.skip_ws();
            match key.as_str() {
                "id" => set_once(&mut id, self.parse_string()?, "id")?,
                "value" => set_once(&mut value, self.parse_file_value()?, "value")?,
                other => return Err(error::format_err(format!("unknown field {other}"))),
            }
            self.skip_ws();
            if self.eat(',') {
                continue;
            }
            self.skip_ws();
            self.expect(')')?;
            break;
        }
        self.leave();
        let id = id.ok_or_else(|| error::format_err("dial entry is missing id"))?;
        let value = value.ok_or_else(|| error::format_err("dial entry is missing value"))?;
        if !dial::valid_id(&id) {
            return Err(error::format_err(format!("dial id {id:?} is not a dotted path")));
        }
        Ok((id, value))
    }

    fn parse_presets(&mut self) -> Result<Vec<TuneFilePreset>, TuneError> {
        self.enter()?;
        self.expect('[')?;
        let mut presets: Vec<TuneFilePreset> = Vec::new();
        loop {
            self.skip_ws();
            if self.eat(']') {
                break;
            }
            if presets.len() >= MAX_PRESETS {
                return Err(error::out_of_range("a tune file holds at most 256 presets"));
            }
            let preset = self.parse_preset()?;
            if presets
                .iter()
                .any(|existing| existing.name == preset.name && existing.kind == preset.kind)
            {
                return Err(error::preset_exists(&preset.name));
            }
            presets.push(preset);
            self.skip_ws();
            if self.eat(',') {
                continue;
            }
            self.skip_ws();
            self.expect(']')?;
            break;
        }
        self.leave();
        Ok(presets)
    }

    fn parse_preset(&mut self) -> Result<TuneFilePreset, TuneError> {
        self.enter()?;
        self.expect('(')?;
        let mut name = None;
        let mut kind = None;
        let mut note = None;
        let mut values = None;
        loop {
            self.skip_ws();
            if self.eat(')') {
                break;
            }
            let key = self.parse_ident()?;
            self.skip_ws();
            self.expect(':')?;
            self.skip_ws();
            match key.as_str() {
                "name" => set_once(&mut name, self.parse_string()?, "name")?,
                "kind" => set_once(&mut kind, self.parse_string()?, "kind")?,
                "note" => set_once(&mut note, self.parse_string()?, "note")?,
                "values" => set_once(&mut values, self.parse_dials()?, "values")?,
                other => return Err(error::format_err(format!("unknown field {other}"))),
            }
            self.skip_ws();
            if self.eat(',') {
                continue;
            }
            self.skip_ws();
            self.expect(')')?;
            break;
        }
        self.leave();
        let name = name.ok_or_else(|| error::format_err("preset is missing name"))?;
        let kind = kind.ok_or_else(|| error::format_err("preset is missing kind"))?;
        let note = note.ok_or_else(|| error::format_err("preset is missing note"))?;
        let values = values.ok_or_else(|| error::format_err("preset is missing values"))?;
        check_preset_name(&name)?;
        if note.len() > MAX_NOTE_LEN {
            return Err(error::format_err("preset note is longer than 512 bytes"));
        }
        Ok(TuneFilePreset {
            name,
            kind: FilePresetKind::parse(&kind)?,
            note,
            values,
        })
    }
}

pub(crate) fn check_preset_name(name: &str) -> Result<(), TuneError> {
    if name.is_empty() || name.len() > MAX_PRESET_NAME {
        return Err(error::format_err("preset name must be 1 to 64 bytes"));
    }
    if name.chars().any(char::is_control) {
        return Err(error::format_err("preset name contains a control character"));
    }
    if name == SHIPPED_BASELINE_NAME {
        return Err(error::preset_reserved());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANONICAL: &str = "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"a.b\", value: 1.5),\n    ],\n    presets: [\n        (\n            name: \"arcade\",\n            kind: \"game\",\n            note: \"snappier\",\n            values: [\n                (id: \"a.b\", value: 2),\n            ],\n        ),\n    ],\n)\n";

    fn must<T>(result: Result<T, TuneError>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{err}"),
        }
    }

    #[test]
    fn canonical_example_round_trips_byte_for_byte() {
        let once = must(canonical_from_text(CANONICAL));
        assert_eq!(once, CANONICAL);
        let twice = must(canonical_from_text(&once));
        assert_eq!(twice, once);
    }

    #[test]
    fn float_ten_rewrites_as_an_integer_and_stays_there() {
        let text = "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"a.b\", value: 10.0),\n    ],\n    presets: [\n    ],\n)\n";
        let once = must(canonical_from_text(text));
        assert!(once.contains("value: 10)"));
        assert!(!once.contains("10.0"));
        let twice = must(canonical_from_text(&once));
        assert_eq!(once, twice);
    }

    #[test]
    fn a_large_float_written_as_an_integer_round_trips() {
        for value in [f32::MAX, -f32::MAX, 1.0e20, -1.0e20] {
            let text = format!(
                "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"cam.far\", value: {value}),\n    ],\n    presets: [\n    ],\n)\n"
            );
            let once = must(canonical_from_text(&text));
            let twice = must(canonical_from_text(&once));
            assert_eq!(once, twice, "{value}");
            let file = must(parse_tune(&once));
            match file.dials.get("cam.far") {
                Some(FileValue::Float(stored)) => assert_eq!(stored.to_bits(), value.to_bits(), "{value}"),
                other => panic!("{value}: {other:?}"),
            }
        }
    }

    #[test]
    fn unknown_field_and_comment_are_refused() {
        let extra = CANONICAL.replacen("version: 1,", "version: 1,\n    extra: 1,", 1);
        match parse_tune(&extra) {
            Err(err) => assert_eq!(err.code(), "tune_format"),
            Ok(_) => panic!("unknown field must fail"),
        }
        assert!(parse_tune("// note\n").is_err());
    }
}
