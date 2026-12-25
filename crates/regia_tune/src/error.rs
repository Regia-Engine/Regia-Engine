// SPDX-License-Identifier: MPL-2.0
//! Stable error codes for live dials. Each code is lowercase ASCII with underscores.

use std::fmt;

/// A refused dial operation. `code` is the protocol token; `message` is never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuneError {
    code: &'static str,
    message: String,
}

impl TuneError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        debug_assert!(!message.is_empty(), "empty tune error message");
        Self { code, message }
    }

    /// Protocol code (`tune_unknown_id`, `tune_editing_locked`, and the rest of the set).
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// One sentence a log or an agent reply can show.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for TuneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for TuneError {}

pub(crate) fn unknown_id(id: &str) -> TuneError {
    TuneError::new("tune_unknown_id", format!("no dial is registered as {id}"))
}

pub(crate) fn kind_mismatch(id: &str) -> TuneError {
    TuneError::new(
        "tune_kind_mismatch",
        format!("value kind does not match dial {id}"),
    )
}

pub(crate) fn editing_locked() -> TuneError {
    TuneError::new(
        "tune_editing_locked",
        "live editing is off in this build; dials still load from data",
    )
}

pub(crate) fn out_of_range(detail: impl Into<String>) -> TuneError {
    TuneError::new("tune_out_of_range", detail)
}

pub(crate) fn duplicate_id(id: &str) -> TuneError {
    TuneError::new("tune_duplicate_id", format!("dial {id} is already registered"))
}

pub(crate) fn format_err(detail: impl Into<String>) -> TuneError {
    TuneError::new("tune_format", detail)
}

pub(crate) fn io_err(detail: impl Into<String>) -> TuneError {
    TuneError::new("tune_io", detail)
}

pub(crate) fn preset_unknown(name: &str) -> TuneError {
    TuneError::new("tune_preset_unknown", format!("no preset named {name}"))
}

pub(crate) fn preset_reserved() -> TuneError {
    TuneError::new(
        "tune_preset_reserved",
        "the name \"Shipped baseline\" is reserved",
    )
}

pub(crate) fn preset_exists(name: &str) -> TuneError {
    TuneError::new(
        "tune_preset_exists",
        format!("a preset named {name} already exists"),
    )
}

pub(crate) fn shipped_pinned() -> TuneError {
    TuneError::new(
        "tune_shipped_pinned",
        "save_as_shipped is off for this set; write a patch instead",
    )
}
