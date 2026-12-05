// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask level-load`: read a sample level-load stamp and print one number (ADR-10505).
//!
//! The file is the JSON object the showcase sample writes (`showcase --level-load-steps N
//! --level-load-out FILE`). The number is the `level_load_ms` field. A missing field is an error
//! with a lowercase code. It is never printed as 0.

use std::path::Path;
use std::process::ExitCode;

/// JSON field this tool reads.
pub const LEVEL_LOAD_MS_FIELD: &str = "level_load_ms";

/// The object has no `level_load_ms`, or the field is null.
pub const MISSING_LEVEL_LOAD_MS: &str = "missing_level_load_ms";

/// `level_load_ms` is present but not a finite JSON number. A string is not coerced.
pub const LEVEL_LOAD_MS_NOT_A_NUMBER: &str = "level_load_ms_not_a_number";

/// The file is not JSON, or the JSON value is not an object.
pub const LEVEL_LOAD_JSON: &str = "level_load_json";

/// The path could not be read.
pub const LEVEL_LOAD_UNREADABLE: &str = "level_load_unreadable";

/// Why a stamp could not be read.
///
/// `code` is lowercase ASCII, digits and `_`, and is what the tool prints on stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelLoadError {
    /// Stable lowercase code.
    pub code: &'static str,
    /// What was wrong.
    pub text: String,
}

impl std::fmt::Display for LevelLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.text)
    }
}

impl std::error::Error for LevelLoadError {}

fn error(code: &'static str, text: impl Into<String>) -> LevelLoadError {
    LevelLoadError {
        code,
        text: text.into(),
    }
}

/// Reads `level_load_ms` from a JSON object.
///
/// A missing key and a null are [`MISSING_LEVEL_LOAD_MS`]. A string, bool, array or object is
/// [`LEVEL_LOAD_MS_NOT_A_NUMBER`]. Invalid JSON and a non-object are [`LEVEL_LOAD_JSON`].
/// An integer JSON number is accepted. This never returns 0 for a missing field.
///
/// # Errors
///
/// See the codes above. The `code` field is the protocol token.
pub fn read_level_load_ms(text: &str) -> Result<f64, LevelLoadError> {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => return Err(error(LEVEL_LOAD_JSON, err.to_string())),
    };
    let Some(object) = value.as_object() else {
        return Err(error(LEVEL_LOAD_JSON, "level-load stamp is a JSON object"));
    };
    let Some(field) = object.get(LEVEL_LOAD_MS_FIELD) else {
        return Err(error(MISSING_LEVEL_LOAD_MS, "level_load_ms is not in the stamp"));
    };
    if field.is_null() {
        return Err(error(MISSING_LEVEL_LOAD_MS, "level_load_ms is null"));
    }
    let Some(ms) = field.as_f64() else {
        return Err(error(
            LEVEL_LOAD_MS_NOT_A_NUMBER,
            "level_load_ms is not a JSON number",
        ));
    };
    if !ms.is_finite() {
        return Err(error(LEVEL_LOAD_MS_NOT_A_NUMBER, "level_load_ms is not finite"));
    }
    Ok(ms)
}

/// Read `path` and print `level_load_ms` on stdout.
///
/// On failure the error code is the first line on stderr and stdout is left alone, so a missing
/// field cannot be read as 0.
pub fn run(path: &Path) -> ExitCode {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("{LEVEL_LOAD_UNREADABLE}");
            eprintln!("level-load: {}: {err}", path.display());
            return ExitCode::from(1);
        }
    };
    match read_level_load_ms(&text) {
        Ok(ms) => {
            println!("{ms}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{}", err.code);
            eprintln!("level-load: {}", err.text);
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("fixtures/level_load.json");

    fn code_is_protocol(code: &str) {
        assert!(!code.is_empty());
        assert!(
            code.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );
    }

    #[test]
    fn fixture_returns_the_stamped_number() {
        let ms = match read_level_load_ms(FIXTURE) {
            Ok(ms) => ms,
            Err(err) => panic!("fixture: {err}"),
        };
        assert_eq!(ms, 1500.0);
        assert_eq!(format!("{ms}"), "1500");
    }

    #[test]
    fn a_missing_field_is_an_error_not_zero() {
        for text in ["{}", "{\"other\": 1}"] {
            match read_level_load_ms(text) {
                Ok(ms) => panic!("missing field returned {ms}, not an error"),
                Err(err) => {
                    assert_eq!(err.code, MISSING_LEVEL_LOAD_MS, "{text}");
                    code_is_protocol(err.code);
                }
            }
        }
        // A stamped zero is a real measurement. A missing field must not become one.
        match read_level_load_ms("{\"level_load_ms\": 0}") {
            Ok(ms) => assert_eq!(ms, 0.0),
            Err(err) => panic!("stamped zero: {err}"),
        }
    }

    #[test]
    fn null_is_a_missing_field() {
        match read_level_load_ms("{\"level_load_ms\": null}") {
            Err(err) => {
                assert_eq!(err.code, MISSING_LEVEL_LOAD_MS);
                code_is_protocol(err.code);
            }
            Ok(ms) => panic!("null was {ms}"),
        }
    }

    #[test]
    fn a_string_is_not_coerced() {
        for text in [
            "{\"level_load_ms\": \"1500\"}",
            "{\"level_load_ms\": \"0\"}",
            "{\"level_load_ms\": true}",
            "{\"level_load_ms\": [1500]}",
        ] {
            match read_level_load_ms(text) {
                Err(err) => {
                    assert_eq!(err.code, LEVEL_LOAD_MS_NOT_A_NUMBER, "{text}");
                    code_is_protocol(err.code);
                }
                Ok(ms) => panic!("{text} was coerced to {ms}"),
            }
        }
    }

    #[test]
    fn invalid_json_and_a_non_object_have_their_own_code() {
        for text in ["not json", "null", "1500", "[1]"] {
            match read_level_load_ms(text) {
                Err(err) => {
                    assert_eq!(err.code, LEVEL_LOAD_JSON, "{text}");
                    code_is_protocol(err.code);
                }
                Ok(ms) => panic!("{text} was {ms}"),
            }
        }
    }

    #[test]
    fn an_integer_a_fraction_and_extra_fields_read() {
        match read_level_load_ms("{\"level_load_ms\": 90}") {
            Ok(ms) => assert_eq!(ms, 90.0),
            Err(err) => panic!("{err}"),
        }
        match read_level_load_ms("{\"host\": \"lab\", \"level_load_ms\": 12.5}") {
            Ok(ms) => assert_eq!(ms, 12.5),
            Err(err) => panic!("{err}"),
        }
    }
}
