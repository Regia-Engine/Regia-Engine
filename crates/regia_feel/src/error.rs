// SPDX-License-Identifier: MPL-2.0
//! The crate's one error type, with stable lowercase codes for tools and the agent protocol.

use std::fmt;

/// Why a recording, a tolerance spec or a comparison was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeelError {
    /// A `.feelrec` text that does not parse or validate. `line` is 1-based; 0 means the whole file
    /// (a missing required key, no channel).
    Recording {
        /// The 1-based line the problem is on, or 0 for the whole file.
        line: usize,
        /// What is wrong.
        reason: String,
    },
    /// A `.feelrec` whose header names another version.
    RecordingVersion {
        /// The version word of the header, as written.
        found: String,
    },
    /// A [`crate::Recorder`] call that would make an invalid recording (a bad channel, a time that does
    /// not increase, a wrong column count).
    Record {
        /// The 0-based row the call would have written.
        row: usize,
        /// What is wrong.
        reason: String,
    },
    /// A `.feeltol.ron` that does not parse or validate.
    Tolerance(String),
    /// A `.feeltol.ron` whose `format_version` is not 1.
    ToleranceVersion {
        /// The version found.
        found: u32,
    },
    /// The two recordings cannot be compared under the tolerance spec: a missing channel, a unit
    /// mismatch, tick columns that differ under `SameTicks`, no overlap, an empty window.
    Compare(String),
    /// Writing the output failed.
    Io(String),
}

impl FeelError {
    /// The stable error code: `feel_recording_invalid`, `feel_recording_version`, `feel_record_invalid`,
    /// `feel_tolerance_invalid`, `feel_tolerance_version`, `feel_compare_invalid` or `feel_io`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Recording { .. } => "feel_recording_invalid",
            Self::RecordingVersion { .. } => "feel_recording_version",
            Self::Record { .. } => "feel_record_invalid",
            Self::Tolerance(_) => "feel_tolerance_invalid",
            Self::ToleranceVersion { .. } => "feel_tolerance_version",
            Self::Compare(_) => "feel_compare_invalid",
            Self::Io(_) => "feel_io",
        }
    }
}

impl fmt::Display for FeelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Recording { line: 0, reason } => write!(f, "feel recording: {reason}"),
            Self::Recording { line, reason } => write!(f, "feel recording line {line}: {reason}"),
            Self::RecordingVersion { found } => {
                write!(
                    f,
                    "feel recording version {found:?} is not supported (this build reads version 1)"
                )
            }
            Self::Record { row, reason } => write!(f, "feel recorder row {row}: {reason}"),
            Self::Tolerance(reason) => write!(f, "feel tolerance: {reason}"),
            Self::ToleranceVersion { found } => {
                write!(
                    f,
                    "feel tolerance format_version {found} is not supported (this build reads version 1)"
                )
            }
            Self::Compare(reason) => write!(f, "feel compare: {reason}"),
            Self::Io(reason) => write!(f, "feel output: {reason}"),
        }
    }
}

impl std::error::Error for FeelError {}
