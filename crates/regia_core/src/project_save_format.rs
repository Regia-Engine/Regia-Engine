// SPDX-License-Identifier: MPL-2.0
//! Versioned records shared by guarded project saves and their format readers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The current guarded-save record version.
pub const VERSION: u32 = 1;
/// Maximum encoded size of a manifest or pending-save record.
pub const MAX_RECORD_BYTES: usize = 16 << 20;

/// Relative authored paths mapped to their saved BLAKE3 content digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Record schema version.
    pub format_version: u32,
    /// Monotonic project revision.
    pub revision: u64,
    /// Contents at this revision, including paths retained from earlier saves.
    pub files: BTreeMap<String, String>,
}

/// The writer a read-only editor should identify to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Holder {
    /// Record schema version.
    pub format_version: u32,
    /// Login name.
    pub user: String,
    /// Host on which the PID is meaningful.
    pub host: String,
    /// Writer process ID.
    pub pid: u32,
}

/// Original contents for a transaction whose working files may be partially written.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    /// Record schema version.
    pub format_version: u32,
    /// Revision before the attempted save.
    pub revision: u64,
    /// Original digest for each affected file. Absent contents mean a newly created file.
    pub before: BTreeMap<String, Option<String>>,
    /// Digest of the prospective manifest. Identifies an already committed attempt after a crash.
    pub manifest_digest: String,
}

fn valid_version(version: u32) -> Result<(), String> {
    if version != VERSION {
        return Err(format!("unsupported guarded-save format version {version}"));
    }
    Ok(())
}

/// Whether the key names a cooked payload eligible for a compound terrain save.
#[must_use]
pub fn is_cooked_payload(key: &str) -> bool {
    let Some(file) = key
        .strip_prefix(".regia/cooked/")
        .or_else(|| key.strip_prefix(".ferrite/cooked/"))
    else {
        return false;
    };
    let Some((platform, file)) = file.split_once('/') else {
        return false;
    };
    platform
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !platform.is_empty()
        && file.strip_suffix(".fckd").is_some_and(|name| {
            name.parse::<crate::id::Guid>()
                .is_ok_and(|id| id.to_string() == name)
        })
}

/// Checks a canonical portable authored-file key. Internal metadata cannot be a payload.
pub fn check_key(key: &str) -> Result<(), String> {
    crate::project_path::check_relative(key).map_err(|e| e.to_string())?;
    if is_cooked_payload(key) {
        return Ok(());
    }
    if key.contains('\\')
        || key.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || [".regia", ".git", ".ferrite"]
                    .iter()
                    .any(|reserved| part.eq_ignore_ascii_case(reserved))
        })
    {
        return Err(format!("invalid guarded-save content path {key:?}"));
    }
    Ok(())
}

/// Checks that file keys can coexist on a case-insensitive project filesystem.
pub fn check_file_keys<'a>(keys: impl IntoIterator<Item = &'a String>) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for key in keys {
        check_key(key)?;
        if !seen.insert(key.to_lowercase()) {
            return Err(format!("ambiguous project file name {key:?}"));
        }
    }
    for key in &seen {
        for (slash, _) in key.match_indices('/') {
            if seen.contains(&key[..slash]) {
                return Err(format!("a file is also a directory in {key:?}"));
            }
        }
    }
    Ok(())
}

fn check_digest(digest: &str) -> Result<(), String> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid BLAKE3 content digest".into());
    }
    Ok(())
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    if bytes.len() > MAX_RECORD_BYTES {
        return Err("guarded-save record exceeds its size limit".into());
    }
    ron::de::from_bytes(bytes).map_err(|e| e.to_string())
}

impl Manifest {
    /// Parses and validates a saved manifest or immutable checkpoint.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let record: Self = decode(bytes)?;
        valid_version(record.format_version)?;
        if record.revision == 0 {
            return Err("saved revision must be positive".into());
        }
        check_file_keys(record.files.keys())?;
        for digest in record.files.values() {
            check_digest(digest)?;
        }
        Ok(record)
    }
}

impl Pending {
    /// Parses rollback metadata before any recovery path is resolved.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let record: Self = decode(bytes)?;
        valid_version(record.format_version)?;
        check_digest(&record.manifest_digest)?;
        check_file_keys(record.before.keys())?;
        for digest in record.before.values().flatten() {
            check_digest(digest)?;
        }
        Ok(record)
    }
}

impl Holder {
    /// Parses the lock owner, including an unknown host (which cannot be automatically reclaimed).
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let record: Self = decode(bytes)?;
        valid_version(record.format_version)?;
        if record.pid == 0
            || [&record.user, &record.host]
                .iter()
                .any(|s| s.is_empty() || s.len() > 512 || s.contains(char::is_control))
        {
            return Err("invalid project lock identity".into());
        }
        Ok(record)
    }
}
