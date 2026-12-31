// SPDX-License-Identifier: MPL-2.0
//! Live dials: a shipped baseline and a tick-queued overlay (ADR-16389).
//!
//! A game loads numbers that are already close, then queues edits while it runs. Edits commit in
//! [`TuneSet::apply_pending`] at a tick boundary, never mid-tick. [`TuneSet::get`] is the value a
//! sim uses. [`TuneSet::shown`] is the value a slider draws, including an edit that has not
//! committed yet.
//!
//! The crate does not draw a panel and does not depend on a GPU or a window. The `ecs` feature
//! copies committed values onto resources and components. The `lua` feature is a pair of plain
//! functions the script host calls; it does not link a scripting runtime.

#![forbid(unsafe_code)]

// The derive emits `::regia_tune::` paths. Tests in this crate need that name.
#[cfg(test)]
extern crate self as regia_tune;

pub mod dial;
pub mod error;
pub mod format;
pub mod set;
pub mod tunable;

#[cfg(feature = "ecs")]
pub mod ecs;
#[cfg(feature = "lua")]
pub mod lua_api;

pub use dial::{
    Dial, DialKind, DialScale, DialSpec, MAX_CHOICES, MAX_DIALS, MAX_GROUP_LEN, MAX_ID_LEN, MAX_LABEL_LEN,
    MAX_NOTE_LEN, TuneValue,
};
pub use error::TuneError;
pub use format::{
    FilePresetKind, FileValue, MAX_PRESET_NAME, MAX_PRESETS, MAX_TUNE_BYTES, SHIPPED_BASELINE_NAME,
    TUNE_FORMAT, TUNE_FORMAT_VERSION, TUNE_MAGIC, TuneFile, TuneFilePreset, canonical_from_text,
    file_to_value, parse_tune, to_canonical, tune_migration_sources, tune_schema_fingerprint, value_to_file,
};
pub use set::{DialRead, JournalEntry, Preset, PresetKind, TuneDelta, TuneEvent, TuneSet, TuneSource};
pub use tunable::Tunable;

#[cfg(test)]
mod schema_hash {
    #[test]
    fn print_schema_hash() {
        let hex = blake3::hash(crate::tune_schema_fingerprint().as_bytes()).to_hex();
        eprintln!("TUNE_SCHEMA_HASH {hex}");
    }
}
