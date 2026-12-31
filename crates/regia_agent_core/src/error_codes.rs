// SPDX-License-Identifier: MPL-2.0
//! The table of stable error codes (spec 23 § 4, ADR-16828).
//!
//! A code is a string with one meaning, for good: a row is never renumbered, never given another
//! meaning and never removed. New codes are added; a code that gets a better name keeps its old
//! one in [`ALIASES`]. `tests/snapshots/error_codes.txt` locks every row.
//!
//! Every error answer carries a code of this table in `data.error_code`. `data.code` stays the
//! field it was: the method's own code or the engine-wide `F0xxx` one. Result data names a code
//! under the same `error_code` key. `errors.explain` answers one row.

use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::protocol::{self, RpcError};

/// One row of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorCode {
    /// The stable code: `F` and four digits, or lowercase ASCII letters, digits and `_`.
    pub code: &'static str,
    /// The JSON-RPC number of the errors that carry the code.
    pub jsonrpc: i64,
    /// What went wrong.
    pub meaning: &'static str,
    /// What to do about it.
    pub fix: &'static str,
}

/// Old codes and the code of the table each one stands for. An old code is still answered by
/// [`lookup`] and `errors.explain`, and a method that sent it in `data.code` still does.
pub static ALIASES: &[(&str, &str)] = &[("invalid_params", "F0002")];

/// The rows that are not in `error_explanations::error_explanations`: code, class, meaning and fix, split
/// by tabs and sorted by code. An empty fix takes the one of its class.
const ROWS: &str = include_str!("error_codes.tsv");

/// The JSON-RPC number and the usual fix of a class of [`ROWS`].
fn class(name: &str) -> (i64, &'static str) {
    match name {
        "params" => (
            protocol::INVALID_PARAMS,
            "Correct the parameter or the file the message names, then call again.",
        ),
        "request" => (
            protocol::INVALID_REQUEST,
            "Bring the app into the state the message names, then call again.",
        ),
        "not_found" => (
            protocol::NOT_FOUND,
            "Use a name or id that a list or status method returns.",
        ),
        "unsupported" => (
            protocol::UNSUPPORTED,
            "Read the message: this build, device or project cannot do it as asked.",
        ),
        "denied" => (
            protocol::PERMISSION_DENIED,
            "Allow it in the settings the message names, or use another method.",
        ),
        "timeout" => (protocol::TIMEOUT, "Try again, or allow more time."),
        "limited" => (protocol::RATE_LIMITED, "Wait, then send fewer calls at a time."),
        _ => (
            protocol::INTERNAL_ERROR,
            "Read the message and logs.read; report it with the call if it repeats.",
        ),
    }
}

/// Every stable code, sorted by code.
pub fn error_codes() -> &'static [ErrorCode] {
    static TABLE: OnceLock<Vec<ErrorCode>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: Vec<ErrorCode> = crate::error_explanations::error_explanations()
            .into_iter()
            .map(|(code, jsonrpc, meaning, fix)| ErrorCode {
                code,
                jsonrpc,
                meaning,
                fix,
            })
            .collect();
        table.extend(ROWS.lines().filter_map(|line| {
            let mut cells = line.split('\t');
            let (code, kind, meaning) = (cells.next()?, cells.next()?, cells.next()?);
            let (jsonrpc, usual) = class(kind);
            Some(ErrorCode {
                code,
                jsonrpc,
                meaning,
                fix: cells.next().filter(|fix| !fix.is_empty()).unwrap_or(usual),
            })
        }));
        // The sort is stable, so the first of two rows with one code stays.
        table.sort_by_key(|row| row.code);
        table.dedup_by_key(|row| row.code);
        table
    })
}

/// The row of `code`, or of the code an old name stands for.
#[must_use]
pub fn lookup(code: &str) -> Option<&'static ErrorCode> {
    let current = ALIASES
        .iter()
        .find(|(old, _)| *old == code)
        .map_or(code, |(_, current)| *current);
    let table = error_codes();
    table
        .binary_search_by_key(&current, |row| row.code)
        .ok()
        .and_then(|at| table.get(at))
}

/// The engine-wide code of a JSON-RPC number.
#[doc(hidden)]
pub fn class_code(jsonrpc: i64) -> &'static str {
    match jsonrpc {
        protocol::PARSE_ERROR => "F0005",
        protocol::INVALID_REQUEST => "F0004",
        protocol::METHOD_NOT_FOUND => "F0008",
        protocol::INVALID_PARAMS => "F0002",
        protocol::NOT_FOUND => "F0003",
        protocol::TIMEOUT => "F0006",
        protocol::RATE_LIMITED => "F0007",
        protocol::UNSUPPORTED => "F0013",
        protocol::PERMISSION_DENIED => "F0012",
        _ => "F0001",
    }
}

fn row_in(data: &Map<String, Value>, key: &str) -> Option<&'static ErrorCode> {
    match data.get(key) {
        Some(Value::String(code)) => lookup(code),
        _ => None,
    }
}

/// Whether `code` is one of the `F0xxx` classes, which say less than a method's own code.
fn is_engine_wide(code: &str) -> bool {
    code.starts_with('F')
}

/// The code in square brackets at the start or the end of a message (`[no_capture] …`).
fn in_message(message: &str) -> Option<&'static ErrorCode> {
    let first = || message.strip_prefix('[')?.split_once(']').map(|(code, _)| code);
    let last = || message.strip_suffix(']')?.rsplit_once('[').map(|(_, code)| code);
    first().and_then(lookup).or_else(|| last().and_then(lookup))
}

/// Puts a code of the table in `data.error_code` of an error that leaves the engine. The most exact
/// one the method gave wins: its `error_code`, a `code` of its own, a `reason`, a code in brackets in
/// the message, then the engine-wide `code`, else the engine-wide code of the JSON-RPC number.
///
/// Nothing the method sent is lost: a missing `data.code` is filled in and any other one stays; an
/// `error_code` that is an old name or that the table does not hold (a host's or an extension's own)
/// moves to `own_code`; data that is no object goes under `detail`. A second call changes nothing.
#[doc(hidden)]
pub fn stamp(error: &mut RpcError) {
    let class = class_code(error.code);
    let mut data = match error.data.take() {
        Some(Value::Object(data)) => data,
        None | Some(Value::Null) => Map::new(),
        Some(other) => Map::from_iter([("detail".to_owned(), other)]),
    };
    if data.get("code").is_none_or(Value::is_null) {
        data.insert("code".into(), class.into());
    }
    let own = row_in(&data, "error_code");
    let code = own
        .or_else(|| row_in(&data, "code").filter(|row| !is_engine_wide(row.code)))
        .or_else(|| row_in(&data, "reason"))
        .or_else(|| in_message(&error.message))
        .or_else(|| row_in(&data, "code"))
        .map_or(class, |row| row.code);
    let replaced = data.insert("error_code".into(), code.into());
    if let Some(other) = replaced.filter(|other| !other.is_null() && *other != code) {
        data.entry("own_code").or_insert(other);
    }
    error.data = Some(Value::Object(data));
}

/// Sets `data.error_code` of an error whose data is an object.
#[doc(hidden)]
pub fn with_code(mut error: RpcError, code: &'static str) -> RpcError {
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("error_code".into(), code.into());
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_table_is_sorted_and_every_row_is_whole() {
        let table = error_codes();
        assert!(table.windows(2).all(|pair| pair[0].code < pair[1].code));
        let written = crate::error_explanations::error_explanations().len() + ROWS.lines().count();
        assert_eq!(
            table.len(),
            written,
            "a code has two rows, so one meaning is hidden"
        );
        for row in table {
            assert!(crate::contract::is_error_code(row.code), "{}", row.code);
            assert!(!row.meaning.trim().is_empty(), "{} has no meaning", row.code);
            assert!(!row.fix.trim().is_empty(), "{} has no fix", row.code);
        }
        for line in ROWS.lines() {
            let cells: Vec<&str> = line.split('\t').collect();
            assert_eq!(cells.len(), 4, "code, class, meaning, fix: {line}");
            assert!(
                [
                    "params",
                    "request",
                    "not_found",
                    "unsupported",
                    "denied",
                    "timeout",
                    "limited",
                    "internal"
                ]
                .contains(&cells[1]),
                "unknown class: {line}"
            );
        }
    }

    /// Adds the codes `tests/snapshots/error_codes.txt` lacks when `REGIA_UPDATE_ERROR_CODES` is
    /// `1`. It never rewrites a row that is there: `tests/error_codes.rs` compares those.
    #[test]
    fn new_codes_are_appended_on_request() {
        if std::env::var("REGIA_UPDATE_ERROR_CODES").as_deref() != Ok("1") {
            return;
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/snapshots/error_codes.txt");
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        let locked: std::collections::BTreeSet<String> = text
            .lines()
            .filter_map(|line| line.split('\t').next())
            .map(str::to_owned)
            .collect();
        for row in error_codes().iter().filter(|row| !locked.contains(row.code)) {
            // FNV-1a, 64 bits.
            let hash = row.meaning.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            });
            text.push_str(&format!("{}\t{}\t{hash:016x}\n", row.code, row.jsonrpc));
        }
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("snapshots directory");
        std::fs::write(&path, text).expect("snapshot");
    }

    /// The editor sends these only in `data.reason`, which the scan of `tests/error_codes.rs` does
    /// not read.
    #[test]
    fn the_reasons_of_rolled_back_and_attribute_calls_are_codes() {
        for reason in ["command_panicked", "nothing_to_copy", "categories_empty"] {
            assert!(lookup(reason).is_some(), "{reason} has no row");
        }
    }

    #[test]
    fn an_old_code_stands_for_a_current_one() {
        for (old, current) in ALIASES {
            assert_eq!(lookup(old).map(|row| row.code), Some(*current), "{old}");
            assert!(
                error_codes().iter().all(|row| row.code != *old),
                "{old} is an alias and a row"
            );
        }
        assert_eq!(lookup("no_such_code_at_all"), None);
    }

    /// What `stamp` makes of `data` on an error with JSON-RPC number `code`.
    fn stamped(code: i64, data: Option<Value>) -> Value {
        let mut error = RpcError {
            code,
            message: "m".into(),
            data,
        };
        stamp(&mut error);
        let once = error.clone();
        stamp(&mut error);
        assert_eq!(once, error, "a second stamp changes nothing");
        error.data.unwrap_or_default()
    }

    #[test]
    fn a_code_in_brackets_in_the_message_counts() {
        for message in [
            "tag.add: `tags` is required [bad_tags]",
            "[bad_tags] `tags` is required",
        ] {
            assert_eq!(
                in_message(message).map(|row| row.code),
                Some("bad_tags"),
                "{message}"
            );
        }
        for message in [
            "pass [x, y]",
            "[x, y] or [x]",
            "see [bad_tags] there",
            "[",
            "]",
            "",
        ] {
            assert_eq!(in_message(message), None, "{message}");
        }
    }

    #[test]
    fn stamp_adds_a_code_of_the_table_and_keeps_what_was_there() {
        use protocol::{INTERNAL_ERROR, INVALID_PARAMS, NOT_FOUND};
        assert_eq!(
            stamped(NOT_FOUND, None),
            json!({ "code": "F0003", "error_code": "F0003" })
        );
        assert_eq!(
            stamped(INTERNAL_ERROR, Some(json!("disk full"))),
            json!({ "detail": "disk full", "code": "F0001", "error_code": "F0001" })
        );
        assert_eq!(
            stamped(
                INVALID_PARAMS,
                Some(json!({ "code": "F0002", "reason": "no_runner" }))
            ),
            json!({ "code": "F0002", "reason": "no_runner", "error_code": "no_runner" })
        );
        assert_eq!(
            stamped(
                INVALID_PARAMS,
                Some(json!({ "code": "F0002", "reason": "free text" }))
            ),
            json!({ "code": "F0002", "reason": "free text", "error_code": "F0002" })
        );
        assert_eq!(
            stamped(INVALID_PARAMS, Some(json!({ "code": "bad_flag" }))),
            json!({ "code": "bad_flag", "error_code": "bad_flag" })
        );
        assert_eq!(
            stamped(INVALID_PARAMS, Some(json!({ "code": "invalid_params" }))),
            json!({ "code": "invalid_params", "error_code": "F0002" })
        );
        assert_eq!(
            stamped(
                INVALID_PARAMS,
                Some(json!({ "code": "F0002", "error_code": "unknown_param" }))
            ),
            json!({ "code": "F0002", "error_code": "unknown_param" })
        );
        assert_eq!(
            stamped(INVALID_PARAMS, Some(json!({ "error_code": "invalid_params" }))),
            json!({ "code": "F0002", "error_code": "F0002", "own_code": "invalid_params" })
        );
        assert_eq!(
            stamped(
                INVALID_PARAMS,
                Some(json!({ "code": "a_games_own", "error_code": "a_games_other" }))
            ),
            json!({ "code": "a_games_own", "error_code": "F0002", "own_code": "a_games_other" })
        );
    }
}
