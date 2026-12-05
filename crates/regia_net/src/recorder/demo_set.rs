// SPDX-License-Identifier: MPL-2.0
//! The `.netdemoset.ron` file format, v1 (`netdemo-set`, spec 103 § 15.2, ADR-10868, format batch 3): a demo that
//! spans level changes.
//!
//! One `.netdemo` holds one level (spec 103 § 6: travel ends a recording with `level_changed`). A cross-level demo is
//! therefore a manifest that lists the per-level recordings of one session in play order, each still a demo of its
//! own. [`NetDemoSet::from_ron_str`] reads `format_version` before the typed parse (a newer file is refused by its
//! version even when its body no longer parses), refuses unknown fields at any depth, and checks the rules of
//! [`NetDemoSet::validate`]. [`NetDemoSet::to_ron_string`] is the canonical writer: an unchanged set re-saves byte for
//! byte.
//!
//! The format is frozen like every content format (`docs/specs/12-assets.md` § 4a): the registry name is
//! [`NETDEMO_SET_FORMAT`], `cargo xtask check-formats` hashes [`netdemo_set_schema_fingerprint`], and
//! `regia upgrade-project` checks a v1 file through [`check_netdemo_set_ron`]. Reference:
//! `docs/formats/netdemoset-ron.md`. The player that plays a set (v0.9) opens each segment with
//! [`NetDemoReader`](super::format::NetDemoReader) and checks its header against the row.

use serde::{Deserialize, Serialize};

/// The `.netdemoset.ron` format version. Version 1 is the first freeze (format batch 3).
pub const NETDEMO_SET_FORMAT_VERSION: u32 = 1;

/// Registry name of the format (`check-formats`, `regia upgrade-project`, the fuzz registry).
pub const NETDEMO_SET_FORMAT: &str = "netdemo-set";

/// File-name suffix of a demo set (`demos/match-07.netdemoset.ron`).
pub const NETDEMO_SET_SUFFIX: &str = ".netdemoset.ron";

/// The most segments a set lists.
pub const MAX_NETDEMO_SET_SEGMENTS: usize = 4096;

/// The longest `file` or `level` text, in bytes (the `.netdemo` header's string limit).
pub const MAX_NETDEMO_SET_TEXT_BYTES: usize = 4096;

/// The largest `.netdemoset.ron` text a loader parses, in bytes.
pub const MAX_NETDEMO_SET_BYTES: usize = 1 << 20;

/// A demo that spans level changes: the per-level `.netdemo` recordings of one session, in play order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetDemoSet {
    /// The format version; [`NETDEMO_SET_FORMAT_VERSION`].
    pub format_version: u32,
    /// The recordings in play order, at least one.
    pub segments: Vec<NetDemoSegment>,
}

/// One level of a [`NetDemoSet`]: a whole `.netdemo` file and what its header and end chunk say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetDemoSegment {
    /// The recording, relative to the set's folder: `/`-separated, ends in `.netdemo`, no `..`, `.` or empty part.
    pub file: String,
    /// The recording's level (its header's `level`).
    pub level: String,
    /// The recording's first tick (its header's `first_tick`).
    pub first_tick: u32,
    /// The recording's last tick (its end chunk's `last_tick`), at least `first_tick`.
    pub last_tick: u32,
    /// The CRC-32 of the recording's header body (bytes 16..20 of the file), so a swapped file is caught at open.
    pub header_crc: u32,
}

/// Why a `.netdemoset.ron` text was refused, or could not be written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetDemoSetError {
    /// The top-level `format_version` could not be read.
    #[error("netdemoset.ron: cannot read format_version: {0}")]
    MissingVersion(String),
    /// The file is at a version this build has no migrator from (any version but v1).
    #[error(
        "no migrator from netdemoset.ron v{0} (format version {0}; this build reads netdemoset.ron v{NETDEMO_SET_FORMAT_VERSION})"
    )]
    UnknownVersion(u32),
    /// RON syntax error, a missing field, a wrong type or an unknown field.
    #[error("netdemoset.ron parse error: {0}")]
    Parse(String),
    /// The text is larger than [`MAX_NETDEMO_SET_BYTES`].
    #[error("netdemoset.ron is {0} bytes; the limit is {MAX_NETDEMO_SET_BYTES}")]
    TooLarge(usize),
    /// The set parsed but breaks a rule of spec 103 § 15.2.
    #[error("invalid demo set: {0}")]
    Invalid(String),
    /// RON serialization failed.
    #[error("netdemoset.ron write error: {0}")]
    Write(String),
}

impl NetDemoSetError {
    /// The lowercase error code: `netdemo_set_version` for an unreadable or unsupported version,
    /// `netdemo_set_parse` for text that is not a v1 set, `netdemo_set_invalid` for a broken rule or an oversize
    /// text, `netdemo_set_write` for a failed write.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingVersion(_) | Self::UnknownVersion(_) => "netdemo_set_version",
            Self::Parse(_) => "netdemo_set_parse",
            Self::TooLarge(_) | Self::Invalid(_) => "netdemo_set_invalid",
            Self::Write(_) => "netdemo_set_write",
        }
    }
}

/// `from` versions of the registered migrations (for `cargo xtask check-formats`): none, v1 is the first version.
#[must_use]
pub fn netdemo_set_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde shape fingerprint of the format: the field lists of [`NetDemoSet`] and [`NetDemoSegment`].
#[must_use]
pub fn netdemo_set_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<NetDemoSet>(),
        serde_field_names::<NetDemoSegment>(),
    ])
}

/// Whether `file` is a segment path the format allows: relative, `/`-separated, every part a plain name, ending in
/// `.netdemo`.
fn segment_path_ok(file: &str) -> bool {
    if file.is_empty()
        || file.len() > MAX_NETDEMO_SET_TEXT_BYTES
        || file.contains('\\')
        || file.contains(':')
        || file.starts_with('/')
        || !file.ends_with(".netdemo")
        || file.rsplit('/').next() == Some(".netdemo")
    {
        return false;
    }
    file.split('/')
        .all(|part| !part.is_empty() && part != "." && part != ".." && !part.chars().any(char::is_control))
}

impl NetDemoSet {
    /// Parses `.netdemoset.ron` text. The size is checked first, then the version (a newer file is refused by its
    /// version even when its body no longer parses), then the typed parse, which refuses unknown fields, then
    /// [`NetDemoSet::validate`].
    ///
    /// # Errors
    ///
    /// [`NetDemoSetError`]: an oversize text, an unreadable or unsupported version, a syntax error or unknown field,
    /// or a broken rule.
    pub fn from_ron_str(text: &str) -> Result<Self, NetDemoSetError> {
        let _span = tracing::trace_span!("netdemo_set::from_ron_str", bytes = text.len()).entered();
        if text.len() > MAX_NETDEMO_SET_BYTES {
            return Err(NetDemoSetError::TooLarge(text.len()));
        }
        let version = regia_core::version::peek_ron_version(text).map_err(NetDemoSetError::MissingVersion)?;
        if version != NETDEMO_SET_FORMAT_VERSION {
            return Err(NetDemoSetError::UnknownVersion(version));
        }
        let set: NetDemoSet = ron::from_str(text).map_err(|e| NetDemoSetError::Parse(e.to_string()))?;
        set.validate()?;
        Ok(set)
    }

    /// The canonical `.netdemoset.ron` text at the current version: fixed field order, every field written, LF line
    /// ends. Writing, reading and writing again gives the same bytes. The writer does not validate.
    ///
    /// # Errors
    ///
    /// [`NetDemoSetError::Write`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, NetDemoSetError> {
        let mut set = self.clone();
        set.format_version = NETDEMO_SET_FORMAT_VERSION;
        ron::ser::to_string_pretty(&set, regia_core::ron_pretty())
            .map_err(|e| NetDemoSetError::Write(e.to_string()))
    }

    /// The rules of spec 103 § 15.2: 1 to [`MAX_NETDEMO_SET_SEGMENTS`] segments; each `file` a relative,
    /// `/`-separated path ending in `.netdemo` with no `..`, `.`, empty or drive part, and no file listed twice; each
    /// `level` non-empty; text fields at most [`MAX_NETDEMO_SET_TEXT_BYTES`]; `first_tick <= last_tick`.
    ///
    /// # Errors
    ///
    /// [`NetDemoSetError::Invalid`] naming the first broken rule and its segment.
    pub fn validate(&self) -> Result<(), NetDemoSetError> {
        let invalid = |m: String| Err(NetDemoSetError::Invalid(m));
        if self.segments.is_empty() {
            return invalid("a set lists at least one segment".to_string());
        }
        if self.segments.len() > MAX_NETDEMO_SET_SEGMENTS {
            return invalid(format!(
                "{} segments; at most {MAX_NETDEMO_SET_SEGMENTS}",
                self.segments.len()
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for (i, s) in self.segments.iter().enumerate() {
            if !segment_path_ok(&s.file) {
                return invalid(format!(
                    "segments[{i}].file: a relative `/`-separated path ending in `.netdemo`, without `..`, `.`, empty or drive parts"
                ));
            }
            if !seen.insert(s.file.as_str()) {
                return invalid(format!("segments[{i}].file: listed twice"));
            }
            if s.level.is_empty() || s.level.len() > MAX_NETDEMO_SET_TEXT_BYTES {
                return invalid(format!(
                    "segments[{i}].level: 1 to {MAX_NETDEMO_SET_TEXT_BYTES} bytes"
                ));
            }
            if s.first_tick > s.last_tick {
                return invalid(format!("segments[{i}]: first_tick is after last_tick"));
            }
        }
        Ok(())
    }
}

/// The `regia upgrade-project` check of a `.netdemoset.ron` file found at version `from`: v1 must load
/// ([`NetDemoSet::from_ron_str`]); any other version is refused with `no migrator from netdemoset.ron v<from>`.
/// Nothing is rewritten: v1 is the current version.
///
/// # Errors
///
/// The refusal message, prefixed with the error code for a v1 file that does not load.
pub fn check_netdemo_set_ron(text: &str, from: u32) -> Result<(), String> {
    if from != NETDEMO_SET_FORMAT_VERSION {
        return Err(NetDemoSetError::UnknownVersion(from).to_string());
    }
    NetDemoSet::from_ron_str(text)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", e.code()))
}

/// A small valid set in canonical text: two levels of one session, the first ended by travel. The fuzz target's
/// fixture and the corpus file `netdemo-set/v1.ron`.
#[must_use]
pub fn fixture_netdemo_set() -> String {
    let set = NetDemoSet {
        format_version: NETDEMO_SET_FORMAT_VERSION,
        segments: vec![
            NetDemoSegment {
                file: "match-07/01-harbor.netdemo".to_string(),
                level: "levels/harbor".to_string(),
                first_tick: 10,
                last_tick: 1_810,
                header_crc: 0x1a2b_3c4d,
            },
            NetDemoSegment {
                file: "match-07/02-lighthouse.netdemo".to_string(),
                level: "levels/lighthouse".to_string(),
                first_tick: 1_900,
                last_tick: 5_400,
                header_crc: 0x5e6f_7081,
            },
        ],
    };
    set.to_ron_string().unwrap_or_default()
}
