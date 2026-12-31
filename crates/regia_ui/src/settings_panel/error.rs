// SPDX-License-Identifier: MPL-2.0
//! Errors from the settings panel. `code` is the agent `data.code` when the call goes through
//! `settings.get`, `settings.set`, `settings.list_tabs` or `settings.apply_preset`.

use std::fmt;

/// Stable lowercase codes. The agent book page lists each one.
pub mod codes {
    /// No settings panel resource, and this call does not create one.
    pub const NO_PANEL: &str = "settings_no_panel";
    /// The tab id is not builtin and not registered.
    pub const UNKNOWN_TAB: &str = "settings_unknown_tab";
    /// The path is not a panel field.
    pub const UNKNOWN_FIELD: &str = "settings_unknown_field";
    /// The value has the wrong shape, or a number the field refuses.
    pub const BAD_VALUE: &str = "settings_bad_value";
    /// `settings.apply_preset` named a tier or mood that is not registered.
    pub const UNKNOWN_PRESET: &str = "settings_unknown_preset";
    /// A required parameter is missing or has the wrong type.
    pub const BAD_PARAMS: &str = "settings_bad_params";
    /// The game id cannot be used as a file name.
    pub const BAD_GAME_ID: &str = "settings_bad_game_id";
    /// The per-game file could not be read or written.
    pub const IO: &str = "settings_io";
}

/// A refused panel edit or file operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsPanelError {
    /// Lowercase code (`settings_bad_value` and the other [`codes`] constants).
    pub code: &'static str,
    /// What was wrong.
    pub message: String,
}

impl SettingsPanelError {
    /// An error with a stable code.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for SettingsPanelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SettingsPanelError {}
