// SPDX-License-Identifier: MPL-2.0
//! Bundle manifest, schema `regia-bundle/1`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::MAX_CHUNK_SIZE;
use crate::bits::MAX_CHUNKS;
use crate::crypto::decode_key;
use crate::error::HandoffError;

/// Schema string stored in [`BundleManifest::schema`].
pub const BUNDLE_SCHEMA: &str = "regia-bundle/1";

/// Default sealed-chunk plaintext size. One mebibyte.
pub const DEFAULT_CHUNK_SIZE: u32 = 1024 * 1024;

/// Store package id for each platform. An empty string means that platform has no package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformPackages {
    /// Android application id.
    pub android: String,
    /// Apple bundle id.
    pub ios: String,
    /// Windows package identity.
    pub windows: String,
    /// Linux package id.
    pub linux: String,
    /// macOS bundle id.
    pub macos: String,
}

/// Description of one player-owned bundle. The bytes live in a separate file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    /// Always [`BUNDLE_SCHEMA`].
    pub schema: String,
    /// Stable id of the game that owns the bundle.
    pub game_id: String,
    /// Name shown while the bundle is in flight.
    pub game_display_name: String,
    /// Package id on each platform the game ships.
    pub packages: PlatformPackages,
    /// Single path segment written into the receiver's inbox.
    pub name: String,
    /// Plaintext size in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 of the plaintext.
    pub sha256: String,
    /// Plaintext bytes per chunk. The last chunk may be shorter.
    pub chunk_size: u32,
    /// Game-defined kind tag. The receiver stores it and does not interpret it.
    pub kind: String,
    /// Game-defined kind revision.
    pub kind_version: u32,
    /// Id of the rules the bundle was built with.
    pub rules_id: String,
    /// Oldest game version that can unpack the bundle.
    pub min_game_version: String,
}

impl BundleManifest {
    /// Reject a manifest this crate will not serve or store.
    pub fn validate(&self) -> Result<(), HandoffError> {
        if self.schema != BUNDLE_SCHEMA {
            return Err(HandoffError::BadManifest("schema".to_string()));
        }
        require_token(&self.game_id, 128, "game_id")?;
        require_token(&self.game_display_name, 200, "game_display_name")?;
        require_token(&self.kind, 64, "kind")?;
        require_token(&self.rules_id, 128, "rules_id")?;
        require_token(&self.min_game_version, 64, "min_game_version")?;
        check_package(&self.packages.android)?;
        check_package(&self.packages.ios)?;
        check_package(&self.packages.windows)?;
        check_package(&self.packages.linux)?;
        check_package(&self.packages.macos)?;
        if !valid_file_name(&self.name) {
            return Err(HandoffError::BadManifest("name".to_string()));
        }
        if self.chunk_size == 0 || self.chunk_size > MAX_CHUNK_SIZE {
            return Err(HandoffError::BadManifest("chunk_size".to_string()));
        }
        if decode_key(&self.sha256).is_err() {
            return Err(HandoffError::BadManifest("sha256".to_string()));
        }
        let _ = self.chunk_count_checked()?;
        Ok(())
    }

    /// JSON object, after [`Self::validate`].
    pub fn to_json(&self) -> Result<String, HandoffError> {
        self.validate()?;
        serde_json::to_string(self).map_err(|err| HandoffError::BadManifest(err.to_string()))
    }

    /// Parse JSON and [`Self::validate`]. Input longer than 64 KiB is rejected.
    pub fn from_json(text: &str) -> Result<Self, HandoffError> {
        if text.len() > 64 * 1024 {
            return Err(HandoffError::BadManifest("too large".to_string()));
        }
        let manifest: Self =
            serde_json::from_str(text).map_err(|err| HandoffError::BadManifest(err.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// How many chunks cover [`Self::size`]. Zero when the size is zero or the manifest is invalid.
    pub fn chunk_count(&self) -> u32 {
        self.chunk_count_checked().unwrap_or(0)
    }

    /// Refuse an empty bundle when a file of its name exists. No byte was received that could
    /// stand for the file it would replace.
    pub(crate) fn refuse_empty_over(&self, final_path: &Path) -> Result<(), HandoffError> {
        if self.size == 0 && final_path.exists() {
            return Err(HandoffError::BadManifest("empty bundle over a file".to_string()));
        }
        Ok(())
    }

    pub(crate) fn chunk_count_checked(&self) -> Result<u32, HandoffError> {
        if self.chunk_size == 0 {
            return Err(HandoffError::BadManifest("chunk_size".to_string()));
        }
        let count = self.size.div_ceil(u64::from(self.chunk_size));
        let count =
            u32::try_from(count).map_err(|_| HandoffError::BadManifest("too many chunks".to_string()))?;
        if count > MAX_CHUNKS {
            return Err(HandoffError::BadManifest("too many chunks".to_string()));
        }
        Ok(count)
    }

    /// Plaintext length of chunk `index`.
    pub(crate) fn plain_len(&self, index: u32) -> Option<u64> {
        let count = self.chunk_count_checked().ok()?;
        if index >= count {
            return None;
        }
        let start = u64::from(index) * u64::from(self.chunk_size);
        Some(self.size.saturating_sub(start).min(u64::from(self.chunk_size)))
    }
}

fn require_token(text: &str, max: usize, field: &str) -> Result<(), HandoffError> {
    if text.is_empty() || text.len() > max || text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(HandoffError::BadManifest(field.to_string()));
    }
    Ok(())
}

fn check_package(text: &str) -> Result<(), HandoffError> {
    if text.len() > 200 || text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(HandoffError::BadManifest("package".to_string()));
    }
    Ok(())
}

/// A single portable path segment.
pub(crate) fn valid_file_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 200 || name == "." || name == ".." || name.contains("..") {
        return false;
    }
    name.bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && !matches!(b, b'/' | b'\\' | b':' | b'\0'))
}
