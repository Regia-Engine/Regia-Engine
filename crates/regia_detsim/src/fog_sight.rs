// SPDX-License-Identifier: MPL-2.0
//! The sight-table file (`.sight.ron`, format `fog-sight`, KI-GP-019, ADR-10405).
//!
//! The table is the same data [`crate::fog::SightTable`] already compiles. This module is the
//! versioned file around it: a strict reader, a v0 → v1 stamp, and the schema fingerprint
//! `cargo xtask check-formats` hashes. Parsing is a load, not a per-tick path.

use serde::{Deserialize, Serialize};

use crate::fog::{KindSight, SightTable};

/// Current `.sight.ron` version. Version 1 is the first published shape. A file with
/// `format_version: 0` (or no version field) migrates by stamping version 1.
pub const FOG_SIGHT_FORMAT_VERSION: u32 = 1;

/// File suffix `regia upgrade-project` recognizes.
pub const FOG_SIGHT_SUFFIX: &str = ".sight.ron";

/// The `from` versions of the registered steps. `0` is a versionless or explicitly zero file.
#[must_use]
pub fn fog_sight_migration_sources() -> Vec<u32> {
    vec![0]
}

/// Wire field names of the file and of one kind row, in struct order.
///
/// `regia_detsim` does not depend on `regia_core`, so this list is the fingerprint instead of
/// `serde_field_names`. A new field belongs in this list and on the file struct or the kind row
/// together.
pub fn fog_sight_schema_fingerprint() -> String {
    let file = [
        "format_version",
        "kinds",
        "unit_m",
        "on_foot_m",
        "building_m",
        "unit_eye_m",
        "on_foot_eye_m",
        "building_eye_m",
    ];
    let kind = ["kind", "radius_m", "stealth", "detector_m", "remember"];
    format!("{};{}", file.join(","), kind.join(","))
}

/// One kind row in a `.sight.ron`. Unknown fields are refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KindRow {
    kind: String,
    radius_m: f32,
    #[serde(default)]
    stealth: bool,
    #[serde(default)]
    detector_m: f32,
    #[serde(default)]
    remember: bool,
}

/// The `.sight.ron` document. Unknown fields are refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SightFile {
    format_version: u32,
    #[serde(default)]
    kinds: Vec<KindRow>,
    unit_m: f32,
    on_foot_m: f32,
    building_m: f32,
    #[serde(default)]
    unit_eye_m: f32,
    #[serde(default)]
    on_foot_eye_m: f32,
    #[serde(default)]
    building_eye_m: f32,
}

impl SightFile {
    fn into_table(self) -> Result<SightTable, String> {
        let table = SightTable {
            kinds: self
                .kinds
                .into_iter()
                .map(|row| {
                    let mut kind = KindSight::new(row.kind, row.radius_m);
                    if row.stealth {
                        kind = kind.stealthed();
                    }
                    if row.detector_m != 0.0 {
                        kind = kind.detector(row.detector_m);
                    }
                    if row.remember {
                        kind = kind.remembered();
                    }
                    kind
                })
                .collect(),
            unit_m: self.unit_m,
            on_foot_m: self.on_foot_m,
            building_m: self.building_m,
            unit_eye_m: self.unit_eye_m,
            on_foot_eye_m: self.on_foot_eye_m,
            building_eye_m: self.building_eye_m,
        };
        if let Some((what, value)) = table.first_invalid() {
            return Err(format!("fog_sight_invalid: {what} is {value}"));
        }
        Ok(table)
    }
}

fn newer_than(version: u32) -> String {
    format!("the sight table is version {version}, newer than this engine reads ({FOG_SIGHT_FORMAT_VERSION})")
}

/// The top-level `format_version` as the `u32` RON reads, or `None` when the key is absent.
///
/// A missing key is version 0 (the stamp migrates it). The document is a [`ron::Value`] map, the
/// same rule as `peek_ron_version`: comments, strings, and nested maps are not the version, and
/// `1_2` is 12.
fn version_of(text: &str) -> Result<u32, String> {
    let value: ron::Value = ron::from_str(text).map_err(|e| e.to_string())?;
    let ron::Value::Map(map) = value else {
        return Err("top level is not a map".to_string());
    };
    let Some(found) = map.get(&ron::Value::String("format_version".to_owned())) else {
        return Ok(0);
    };
    match found {
        ron::Value::Number(number) => ron::Value::Number(*number)
            .into_rust::<u32>()
            .map_err(|_| "format_version is not a valid u32".to_string()),
        _ => Err("format_version is not a number".to_string()),
    }
}

/// Reads a `.sight.ron`. Version 0 and a missing `format_version` become version 1.
/// A version above [`FOG_SIGHT_FORMAT_VERSION`] is refused before the typed parse.
///
/// The version is the top-level RON number (`1_2` is 12, `0x2` is 2). A comment, a string,
/// and a nested field are not that number.
///
/// # Errors
/// A parse error, a future version, or a radius that is negative or not finite. The message
/// names the version when the file is newer than this engine.
pub fn from_ron_str(text: &str) -> Result<SightTable, String> {
    let version = version_of(text)?;
    if version > FOG_SIGHT_FORMAT_VERSION {
        return Err(newer_than(version));
    }
    let stamped = if version < FOG_SIGHT_FORMAT_VERSION {
        stamp_version(text)?
    } else {
        text.to_owned()
    };
    let file: SightFile = ron::from_str(&stamped).map_err(|e| e.to_string())?;
    // A stamp that rewrites only a digit prefix can turn `0_0` into `1_0` (10). Refuse that
    // here so a future spelling never loads as the current table.
    if file.format_version > FOG_SIGHT_FORMAT_VERSION {
        return Err(newer_than(file.format_version));
    }
    file.into_table()
}

/// Writes `table` at the current version.
///
/// # Errors
/// When serialization fails.
pub fn to_ron_string(table: &SightTable) -> Result<String, String> {
    let file = SightFile {
        format_version: FOG_SIGHT_FORMAT_VERSION,
        kinds: table
            .kinds
            .iter()
            .map(|row| KindRow {
                kind: row.kind.clone(),
                radius_m: row.radius_m,
                stealth: row.stealth,
                detector_m: row.detector_m,
                remember: row.remember,
            })
            .collect(),
        unit_m: table.unit_m,
        on_foot_m: table.on_foot_m,
        building_m: table.building_m,
        unit_eye_m: table.unit_eye_m,
        on_foot_eye_m: table.on_foot_eye_m,
        building_eye_m: table.building_eye_m,
    };
    // `regia_core::ron_pretty()`'s layout with `\n` line ends on every host (the default writes `\r\n`
    // on Windows): this crate is on the lockstep closure and depends on no foundation crate, so it
    // builds the same config here, as `ai::UtilityCatalogue::to_ron` does (the `ron_pretty_lint` test,
    // ADR-11460).
    let pretty: ron::ser::PrettyConfig = Default::default();
    ron::ser::to_string_pretty(&file, pretty.new_line("\n")).map_err(|e| e.to_string())
}

/// `regia upgrade-project` step from version 0: stamp version 1 and re-read.
///
/// # Errors
/// The same errors as [`from_ron_str`], plus a missing place to write the version.
pub fn migrate_bytes(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != 0 {
        return Err(format!("no migrator registered from v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let table = from_ron_str(text)?;
    to_ron_string(&table).map(String::into_bytes)
}

/// Inserts `format_version: 1` after the struct's `(`, or rewrites an existing top-level
/// integer (the whole literal, so `0_0` and `0x0` become `1`). Comments elsewhere stay.
fn stamp_version(text: &str) -> Result<String, String> {
    if let Some((start, end)) = format_version_literal(text) {
        let mut out = String::with_capacity(text.len() + 4);
        out.push_str(&text[..start]);
        out.push_str(&FOG_SIGHT_FORMAT_VERSION.to_string());
        out.push_str(&text[end..]);
        return Ok(out);
    }
    let open = struct_open(text).ok_or("a sight table is a RON struct")?;
    let mut out = String::with_capacity(text.len() + 24);
    out.push_str(&text[..=open]);
    out.push_str("format_version: 1, ");
    out.push_str(&text[open + 1..]);
    Ok(out)
}

/// Byte range of the top-level `format_version` integer. Comments, strings, and nested values
/// are skipped. `None` when that key is not at the top level.
fn format_version_literal(text: &str) -> Option<(usize, usize)> {
    let key = b"format_version";
    let bytes = text.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = skip_string(bytes, i),
            b'r' if raw_string_end(bytes, i).is_some() => i = raw_string_end(bytes, i)?,
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = skip_line_comment(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_block_comment(bytes, i)?;
            }
            b'#' if attribute_end(bytes, i).is_some() => i = attribute_end(bytes, i)?,
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 1
                && bytes[i..].starts_with(key)
                && (i == 0 || !ident(bytes[i - 1]))
                && !bytes.get(i + key.len()).is_some_and(|b| ident(*b)) =>
            {
                let mut j = skip_gap(bytes, i + key.len())?;
                if bytes.get(j) != Some(&b':') {
                    i += key.len();
                    continue;
                }
                j = skip_gap(bytes, j + 1)?;
                let end = int_literal_end(bytes, j)?;
                return Some((j, end));
            }
            _ => i += 1,
        }
    }
    None
}

/// Index of the `(` that opens the top-level struct. A `(` in a comment, a string, or an
/// attribute is not it.
fn struct_open(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = skip_string(bytes, i),
            b'r' if raw_string_end(bytes, i).is_some() => i = raw_string_end(bytes, i)?,
            b'/' if bytes.get(i + 1) == Some(&b'/') => i = skip_line_comment(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_block_comment(bytes, i)?,
            b'#' if attribute_end(bytes, i).is_some() => i = attribute_end(bytes, i)?,
            b'(' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn skip_gap(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match bytes.get(at).copied() {
            Some(b) if b.is_ascii_whitespace() => at += 1,
            Some(b'/') if bytes.get(at + 1) == Some(&b'/') => at = skip_line_comment(bytes, at),
            Some(b'/') if bytes.get(at + 1) == Some(&b'*') => at = skip_block_comment(bytes, at)?,
            _ => return Some(at),
        }
    }
}

fn skip_line_comment(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && bytes[at] != b'\n' {
        at += 1;
    }
    at
}

fn skip_block_comment(bytes: &[u8], mut at: usize) -> Option<usize> {
    at += 2;
    let mut depth = 1u32;
    while at < bytes.len() && depth > 0 {
        match (bytes[at], bytes.get(at + 1)) {
            (b'/', Some(b'*')) => {
                depth += 1;
                at += 2;
            }
            (b'*', Some(b'/')) => {
                depth -= 1;
                at += 2;
            }
            _ => at += 1,
        }
    }
    (depth == 0).then_some(at)
}

fn skip_string(bytes: &[u8], mut at: usize) -> usize {
    at += 1;
    while at < bytes.len() && bytes[at] != b'"' {
        if bytes[at] == b'\\' && at + 1 < bytes.len() {
            at += 2;
        } else {
            at += 1;
        }
    }
    if at < bytes.len() {
        at += 1;
    }
    at
}

/// End index of a `r"..."`, `r#"..."#`, or `r##"..."##` starting at `at`, when `at` is one.
fn raw_string_end(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'r') {
        return None;
    }
    let mut hashes = 0usize;
    let mut j = at + 1;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"'
            && bytes
                .get(j + 1..j + 1 + hashes)
                .is_some_and(|tail| tail.iter().all(|b| *b == b'#'))
        {
            return Some(j + 1 + hashes);
        }
        j += 1;
    }
    None
}

/// End index of a `#[...]` or `#![...]` attribute starting at `at`, when `at` is one.
fn attribute_end(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'#') {
        return None;
    }
    let mut j = at + 1;
    if bytes.get(j) == Some(&b'!') {
        j += 1;
    }
    if bytes.get(j) != Some(&b'[') {
        return None;
    }
    j += 1;
    let mut depth = 1u32;
    while j < bytes.len() && depth > 0 {
        match bytes[j] {
            b'"' => j = skip_string(bytes, j),
            b'r' if raw_string_end(bytes, j).is_some() => j = raw_string_end(bytes, j)?,
            b'/' if bytes.get(j + 1) == Some(&b'/') => j = skip_line_comment(bytes, j),
            b'/' if bytes.get(j + 1) == Some(&b'*') => j = skip_block_comment(bytes, j)?,
            b'[' => {
                depth += 1;
                j += 1;
            }
            b']' => {
                depth -= 1;
                j += 1;
            }
            _ => j += 1,
        }
    }
    (depth == 0).then_some(j)
}

/// End index of the RON integer literal at `at` (sign, base prefix, underscores, type suffix).
fn int_literal_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    if matches!(bytes.get(at), Some(b'+' | b'-')) {
        at += 1;
    }
    if matches!(bytes.get(at..at + 2), Some([b'0', b'x' | b'b' | b'o'])) {
        at += 2;
    }
    let digits = at;
    while bytes.get(at).is_some_and(|b| b.is_ascii_hexdigit() || *b == b'_') {
        at += 1;
    }
    if at == digits {
        return None;
    }
    const SUFFIXES: [&[u8]; 10] = [
        b"u128", b"u64", b"u32", b"u16", b"u8", b"i128", b"i64", b"i32", b"i16", b"i8",
    ];
    for suffix in SUFFIXES {
        let end = at + suffix.len();
        if bytes.get(at..end) == Some(suffix)
            && !bytes
                .get(end)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return Some(end);
        }
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = r#"(
        format_version: 1,
        unit_m: 150.0,
        on_foot_m: 60.0,
        building_m: 200.0,
        kinds: [(kind: "scout", radius_m: 80.0)],
    )"#;

    #[test]
    fn a_v1_sight_table_round_trips_and_a_future_version_is_named() {
        let table = from_ron_str(V1).expect("v1");
        assert_eq!(table.radius_m("scout", crate::fog::SightClass::Unit), 80.0);
        let text = to_ron_string(&table).expect("write");
        assert!(text.contains("format_version: 1"), "{text}");
        let again = from_ron_str(&text).expect("again");
        assert_eq!(again, table);
        let future = V1.replacen("format_version: 1", "format_version: 2", 1);
        let err = from_ron_str(&future).expect_err("future");
        assert!(err.contains('2') && err.contains('1'), "{err}");
    }

    #[test]
    fn version_zero_and_a_missing_version_stamp_to_v1() {
        let zero = V1.replacen("format_version: 1", "format_version: 0", 1);
        let table = from_ron_str(&zero).expect("v0");
        assert_eq!(table.unit_m, 150.0);
        let bare = V1.replacen("format_version: 1,", "", 1);
        assert!(from_ron_str(&bare).is_ok(), "a versionless file is v0");
        let bytes = migrate_bytes(zero.as_bytes(), 0).expect("migrate");
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(text.contains("format_version: 1"), "{text}");
        match migrate_bytes(b"", 1) {
            Err(err) if err.starts_with("no migrator registered") => {}
            other => panic!("a version other than 0 has no migrator: {other:?}"),
        }
    }

    #[test]
    fn the_fingerprint_names_the_file_and_the_kind_row() {
        let fp = fog_sight_schema_fingerprint();
        for field in ["format_version", "unit_eye_m", "detector_m", "remember"] {
            assert!(fp.contains(field), "{fp}");
        }
        assert_eq!(fog_sight_migration_sources(), vec![0]);
    }

    /// RON reads `1_2` as twelve. The version gate must refuse that file. A digit-prefix
    /// scan that stops at `_` treats it as version 1 and the typed parse then loads 12.
    #[test]
    fn a_ron_underscore_does_not_hide_a_future_sight_version() {
        let text = r"(
            format_version: 1_2,
            unit_m: 1.0,
            on_foot_m: 1.0,
            building_m: 1.0,
        )";
        let err = from_ron_str(text).expect_err("RON integer 1_2 is 12, newer than version 1");
        assert!(
            err.contains("12"),
            "the refusal must name the RON value 12, not the digit prefix: {err}"
        );
    }

    /// RON reads `0_2` as two. Stamping only the leading digit run rewrites it to `1_2`
    /// (twelve) and the load then succeeds. A newer file must be refused before any rewrite.
    #[test]
    fn an_underscore_version_two_is_refused_before_it_is_stamped() {
        let text = r"(
            format_version: 0_2,
            unit_m: 1.0,
            on_foot_m: 1.0,
            building_m: 1.0,
        )";
        let err = from_ron_str(text).expect_err("RON integer 0_2 is 2, newer than version 1");
        assert!(
            err.contains('2') && !err.contains("12"),
            "must refuse version 2, not rewrite the prefix into 12 and load or report that: {err}"
        );
    }

    /// A comment that mentions `format_version` is not the file's version.
    #[test]
    fn a_comment_does_not_replace_the_sight_version() {
        let text = "// format_version: 9\n(\n    format_version: 1,\n    unit_m: 1.0,\n    \
                    on_foot_m: 1.0,\n    building_m: 1.0,\n)\n";
        let table = from_ron_str(text).expect("the comment is not the version");
        assert_eq!(table.unit_m, 1.0);
    }

    /// A kind name that contains the key is not the file's version.
    #[test]
    fn a_kind_name_does_not_replace_the_sight_version() {
        let text = r#"(
            kinds: [(kind: "note format_version: 9", radius_m: 1.0)],
            format_version: 1,
            unit_m: 1.0,
            on_foot_m: 1.0,
            building_m: 1.0,
        )"#;
        let table = from_ron_str(text).expect("a kind name is not the version");
        assert_eq!(table.unit_m, 1.0);
        assert_eq!(
            table.radius_m("note format_version: 9", crate::fog::SightClass::Unit),
            1.0
        );
    }

    /// A missing version is 0. The stamp belongs on the struct, not on a `(` inside a comment.
    #[test]
    fn a_versionless_file_with_a_paren_in_a_comment_still_stamps() {
        let text = "// (draft)\n(\n    unit_m: 1.0,\n    on_foot_m: 1.0,\n    building_m: 1.0,\n)\n";
        let table = from_ron_str(text).expect("a missing version is 0 and stamps to 1");
        assert_eq!(table.unit_m, 1.0);
        let bytes = migrate_bytes(text.as_bytes(), 0).expect("migrate the versionless file");
        let out = String::from_utf8(bytes).expect("utf8");
        assert!(
            out.contains("format_version: 1"),
            "the migrator must stamp version 1: {out}"
        );
        from_ron_str(&out).expect("the stamped file loads");
    }

    /// `0x2`, `0b10`, `0o2`, `2u32` and `1_0` are the integers RON reads, and each is newer than 1.
    #[test]
    fn a_future_sight_version_is_refused_in_every_ron_integer_spelling() {
        for (spelling, value) in [
            ("2", "2"),
            ("0x2", "2"),
            ("0b10", "2"),
            ("0o2", "2"),
            ("2u32", "2"),
            ("1_0", "10"),
            ("0x1_0", "16"),
        ] {
            let text = format!(
                "(\n    format_version: {spelling},\n    unit_m: 1.0,\n    on_foot_m: 1.0,\n    \
                 building_m: 1.0,\n)\n"
            );
            let err = from_ron_str(&text).expect_err(spelling);
            assert!(
                err.contains(&format!("version {value}")),
                "{spelling} must be refused as version {value}: {err}"
            );
        }
    }

    /// A zero written as `0x0` or `0_0` is version 0. The stamp replaces the whole literal.
    #[test]
    fn a_zero_in_another_spelling_still_stamps() {
        for spelling in ["0x0", "0b0", "0o0", "0_0", "0u32"] {
            let text = format!(
                "(\n    format_version: {spelling},\n    unit_m: 1.0,\n    on_foot_m: 1.0,\n    \
                 building_m: 1.0,\n)\n"
            );
            let table = from_ron_str(&text).expect(spelling);
            assert_eq!(table.unit_m, 1.0, "{spelling}");
        }
    }

    /// A `(` inside a block comment is not the struct the stamp writes into.
    #[test]
    fn a_block_comment_paren_does_not_take_the_stamp() {
        let text = "/* (draft) */\n(\n    unit_m: 1.0,\n    on_foot_m: 1.0,\n    building_m: 1.0,\n)\n";
        let table = from_ron_str(text).expect("the block comment is not the struct");
        assert_eq!(table.unit_m, 1.0);
    }
}
