// SPDX-License-Identifier: MPL-2.0
//! Single-file `.regiabundle` container for share-sheet and Files-app import (ADR-16560).
//!
//! Layout (version 1):
//! - bytes `0..8`: ASCII magic `RGBNDL\0\0`
//! - bytes `8..12`: container version as little-endian `u32` (`1`)
//! - bytes `12..16`: UTF-8 JSON manifest byte length as little-endian `u32` (`1..=65536`)
//! - bytes `16..16+manifest_len`: `regia-bundle/1` JSON (`BundleManifest`, unmodified schema)
//! - remaining bytes: exact plaintext payload (`manifest.size` bytes, SHA-256 matching `manifest.sha256`)
//!
//! Files without this header, with an unknown version, with trailing or missing bytes, with a
//! mismatched `game_id`, or with a mismatched SHA-256 are refused before anything is committed to
//! the inbox.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use ring::digest::{Context, SHA256};

use crate::crypto::encode_hex;
use crate::error::HandoffError;
use crate::manifest::{BUNDLE_SCHEMA, BundleManifest, DEFAULT_CHUNK_SIZE, PlatformPackages};
use crate::platform;

/// Eight-byte magic prefix of a `.regiabundle` container.
pub const REGIABUNDLE_MAGIC: &[u8; 8] = b"RGBNDL\0\0";

/// Current `.regiabundle` container format version.
pub const REGIABUNDLE_VERSION: u32 = 1;

/// Filename extension for `.regiabundle` containers (without the leading dot).
pub const REGIABUNDLE_EXTENSION: &str = "regiabundle";

/// Uniform Type Identifier exported by every Regia game on iOS.
pub const REGIABUNDLE_UTTYPE: &str = "org.regiaengine.bundle";

const HEADER_LEN: usize = 16;
const MAX_MANIFEST_LEN: usize = 64 * 1024;
const STREAM_BUF_LEN: usize = 64 * 1024;

/// The versions a built-in migration step leaves (`from` side). Version 1 is the first version, and
/// [`import_regiabundle`] refuses any other.
#[must_use]
pub fn regiabundle_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serialized shape of a `.regiabundle` file for `cargo xtask check-formats` (entry
/// `regiabundle`): the header fields in file order, then every manifest key with its JSON type.
///
/// The manifest part is read back from a serialized [`BundleManifest`], so a field added, renamed
/// or retyped there changes the text. Keys are sorted: `serde_json` keeps or sorts them depending
/// on a feature another crate in the build may turn on.
#[must_use]
pub fn regiabundle_schema_fingerprint() -> String {
    fn shape(value: &serde_json::Value) -> String {
        use serde_json::Value;
        match value {
            Value::Null => "null".to_string(),
            Value::Bool(_) => "bool".to_string(),
            Value::Number(_) => "number".to_string(),
            Value::String(_) => "string".to_string(),
            Value::Array(items) => format!("[{}]", items.first().map(shape).unwrap_or_default()),
            Value::Object(map) => {
                let mut keys: Vec<String> = map.iter().map(|(k, v)| format!("{k}:{}", shape(v))).collect();
                keys.sort();
                format!("{{{}}}", keys.join(","))
            }
        }
    }
    let manifest = BundleManifest {
        schema: BUNDLE_SCHEMA.to_string(),
        game_id: String::new(),
        game_display_name: String::new(),
        packages: PlatformPackages {
            android: String::new(),
            ios: String::new(),
            windows: String::new(),
            linux: String::new(),
            macos: String::new(),
        },
        name: String::new(),
        size: 0,
        sha256: String::new(),
        chunk_size: DEFAULT_CHUNK_SIZE,
        kind: String::new(),
        kind_version: 0,
        rules_id: String::new(),
        min_game_version: String::new(),
    };
    let manifest = serde_json::to_value(&manifest).unwrap_or_default();
    format!(
        "magic:{};version:u32le;manifest_len:u32le(1..={MAX_MANIFEST_LEN});manifest:{BUNDLE_SCHEMA}{};payload:bytes(size)",
        REGIABUNDLE_MAGIC.escape_ascii(),
        shape(&manifest)
    )
}

/// Pack `payload_path` and `manifest` into a version-1 `.regiabundle` file at `dest_path`.
///
/// The manifest is validated first. The payload length and SHA-256 are checked while streaming so
/// multi-gigabyte bundles do not buffer in memory. Writes through a sibling `.tmp` file and
/// renames atomically into place.
pub fn write_regiabundle(
    manifest: &BundleManifest,
    payload_path: &Path,
    dest_path: &Path,
) -> Result<(), HandoffError> {
    let manifest_json = manifest.to_json()?;
    let manifest_bytes = manifest_json.as_bytes();
    if manifest_bytes.is_empty() || manifest_bytes.len() > MAX_MANIFEST_LEN {
        return Err(HandoffError::BadManifest("manifest length".to_string()));
    }
    let meta = fs::metadata(payload_path)?;
    if meta.len() != manifest.size {
        return Err(HandoffError::HashMismatch);
    }

    let tmp_path = temp_sibling(dest_path, ".tmp");
    let result = (|| -> Result<(), HandoffError> {
        let mut src = File::open(payload_path)?;
        let mut dst = File::create(&tmp_path)?;

        let manifest_len = u32::try_from(manifest_bytes.len())
            .map_err(|_| HandoffError::BadManifest("manifest length".to_string()))?;
        dst.write_all(REGIABUNDLE_MAGIC)?;
        dst.write_all(&REGIABUNDLE_VERSION.to_le_bytes())?;
        dst.write_all(&manifest_len.to_le_bytes())?;
        dst.write_all(manifest_bytes)?;

        let mut ctx = Context::new(&SHA256);
        let mut buf = vec![0u8; STREAM_BUF_LEN];
        let mut copied = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ctx.update(&buf[..n]);
            dst.write_all(&buf[..n])?;
            copied = copied.saturating_add(u64::try_from(n).unwrap_or(0));
        }
        if copied != manifest.size {
            return Err(HandoffError::HashMismatch);
        }
        let digest = ctx.finish();
        let got_hex = encode_hex(digest.as_ref());
        if !got_hex.eq_ignore_ascii_case(&manifest.sha256) {
            return Err(HandoffError::HashMismatch);
        }
        dst.sync_all()?;
        drop(dst);
        fs::rename(&tmp_path, dest_path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Read and validate only the header and `regia-bundle/1` manifest from a `.regiabundle` file.
pub fn inspect_regiabundle(source: &Path) -> Result<BundleManifest, HandoffError> {
    let mut file = File::open(source)?;
    let total_len = file.metadata()?.len();
    let (manifest, header_and_manifest_len) = read_header_and_manifest(&mut file)?;
    let expected_len = header_and_manifest_len
        .checked_add(manifest.size)
        .ok_or_else(|| HandoffError::BadManifest("size overflow".to_string()))?;
    if total_len != expected_len {
        return Err(HandoffError::HashMismatch);
    }
    Ok(manifest)
}

/// Import an incoming `.regiabundle` file into `inbox_dir`, verifying its manifest, `game_id`,
/// length, and SHA-256 before atomically committing `inbox_dir/{manifest.name}`.
///
/// Refuses:
/// - files without a valid `.regiabundle` header or manifest (`HandoffError::BadManifest`),
/// - containers with an unsupported version (`HandoffError::BadManifest`),
/// - manifests whose `game_id` does not match `expected_game_id` (`HandoffError::BadManifest`),
/// - truncated files, files with trailing bytes, or files whose payload SHA-256 differs
///   (`HandoffError::HashMismatch`).
pub fn import_regiabundle(
    source: &Path,
    expected_game_id: &str,
    inbox_dir: &Path,
) -> Result<(PathBuf, BundleManifest), HandoffError> {
    if expected_game_id.is_empty() {
        return Err(HandoffError::BadManifest("expected_game_id".to_string()));
    }
    if !inbox_dir.is_dir() {
        return Err(HandoffError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "inbox directory missing",
        )));
    }

    let mut file = File::open(source)?;
    let total_len = file.metadata()?.len();
    let (manifest, payload_offset) = read_header_and_manifest(&mut file)?;

    if manifest.game_id != expected_game_id {
        return Err(HandoffError::BadManifest(format!(
            "game_id mismatch: got {:?}, expected {:?}",
            manifest.game_id, expected_game_id
        )));
    }

    let expected_len = payload_offset
        .checked_add(manifest.size)
        .ok_or_else(|| HandoffError::BadManifest("size overflow".to_string()))?;
    if total_len != expected_len {
        return Err(HandoffError::HashMismatch);
    }

    let final_path = inbox_dir.join(&manifest.name);
    manifest.refuse_empty_over(&final_path)?;
    let tmp_path = temp_sibling(&final_path, ".regia-import.tmp");

    let outcome = (|| -> Result<(), HandoffError> {
        let mut out = File::create(&tmp_path)?;
        let mut ctx = Context::new(&SHA256);
        let mut buf = vec![0u8; STREAM_BUF_LEN];
        let mut remaining = manifest.size;

        while remaining > 0 {
            let cap =
                usize::try_from(remaining.min(u64::try_from(buf.len()).unwrap_or(0))).unwrap_or(buf.len());
            let n = file.read(&mut buf[..cap])?;
            if n == 0 {
                return Err(HandoffError::HashMismatch);
            }
            ctx.update(&buf[..n]);
            out.write_all(&buf[..n])?;
            remaining -= u64::try_from(n).unwrap_or(0);
        }

        // Confirm no extra bytes remain past `manifest.size`.
        let mut extra = [0u8; 1];
        if file.read(&mut extra)? != 0 {
            return Err(HandoffError::HashMismatch);
        }

        let digest = ctx.finish();
        let got_hex = encode_hex(digest.as_ref());
        if !got_hex.eq_ignore_ascii_case(&manifest.sha256) {
            return Err(HandoffError::HashMismatch);
        }

        out.sync_all()?;
        drop(out);
        fs::rename(&tmp_path, &final_path)?;
        let _ = platform::exclude_from_backup(inbox_dir);
        let _ = platform::exclude_from_backup(&final_path);
        Ok(())
    })();

    if let Err(err) = outcome {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok((final_path, manifest))
}

fn read_header_and_manifest(file: &mut File) -> Result<(BundleManifest, u64), HandoffError> {
    let mut header = [0u8; HEADER_LEN];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(HandoffError::BadManifest("missing manifest header".to_string()));
        }
        Err(err) => return Err(HandoffError::Io(err)),
    }
    if &header[..8] != REGIABUNDLE_MAGIC {
        return Err(HandoffError::BadManifest("missing manifest header".to_string()));
    }
    let version = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if version != REGIABUNDLE_VERSION {
        return Err(HandoffError::BadManifest(format!(
            "unsupported container version {version}"
        )));
    }
    let manifest_len = usize::try_from(u32::from_le_bytes([
        header[12], header[13], header[14], header[15],
    ]))
    .map_err(|_| HandoffError::BadManifest("manifest length".to_string()))?;
    if manifest_len == 0 || manifest_len > MAX_MANIFEST_LEN {
        return Err(HandoffError::BadManifest("manifest length".to_string()));
    }
    let mut json_bytes = vec![0u8; manifest_len];
    match file.read_exact(&mut json_bytes) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(HandoffError::BadManifest("truncated manifest".to_string()));
        }
        Err(err) => return Err(HandoffError::Io(err)),
    }
    let json_text = std::str::from_utf8(&json_bytes)
        .map_err(|_| HandoffError::BadManifest("manifest utf8".to_string()))?;
    let manifest = BundleManifest::from_json(json_text)?;
    let offset = u64::try_from(HEADER_LEN)
        .unwrap_or(16)
        .saturating_add(u64::try_from(manifest_len).unwrap_or(0));
    Ok((manifest, offset))
}

fn temp_sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}
