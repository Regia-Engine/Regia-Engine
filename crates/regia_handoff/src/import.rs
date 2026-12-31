// SPDX-License-Identifier: MPL-2.0
//! Cross-app bundle import from a granted stream (`org.regiaengine.companion.IMPORT_BUNDLE`,
//! spec 146 § 9, ADR-16558).
//!
//! All validation, streaming copy, SHA-256 verification, and atomic inbox placement live in Rust.
//! The Android shim only captures the intent and hands over a detached read file descriptor for
//! the `FileProvider` `content://` URI.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::crypto::encode_hex;
use crate::error::HandoffError;
use crate::manifest::BundleManifest;
use crate::receiver::{ReceiveEvent, ReceiveHandle, Shared};

/// Android intent action declared by every Regia game's generated shim.
pub const IMPORT_BUNDLE_ACTION: &str = "org.regiaengine.companion.IMPORT_BUNDLE";

/// Intent string extra carrying the `regia-bundle/1` manifest JSON.
pub const EXTRA_MANIFEST: &str = "org.regiaengine.companion.EXTRA_MANIFEST";

const COPY_BUF_SIZE: usize = 64 * 1024;
const PROGRESS_STEP_BYTES: u64 = 1024 * 1024;

/// Parameters for importing one granted stream into a game's inbox.
pub struct ImportRequest<'a> {
    /// Expected [`BundleManifest::game_id`]. A mismatch is refused before reading the stream.
    pub expected_game_id: &'a str,
    /// Raw manifest JSON from [`EXTRA_MANIFEST`]. `None` or empty is refused.
    pub manifest_json: Option<&'a str>,
    /// Inbox directory where the verified bundle will be atomically placed.
    pub dest_dir: &'a Path,
}

/// Validates an inbound `IMPORT_BUNDLE` manifest extra against `expected_game_id`.
///
/// Refuses missing/empty manifests, malformed `regia-bundle/1` JSON, unsafe file names, and
/// mismatched game ids.
pub fn validate_import_manifest(
    manifest_json: Option<&str>,
    expected_game_id: &str,
) -> Result<BundleManifest, HandoffError> {
    if expected_game_id.is_empty() {
        return Err(HandoffError::BadManifest("game_id_mismatch".to_string()));
    }
    let Some(raw) = manifest_json.filter(|s| !s.trim().is_empty()) else {
        return Err(HandoffError::BadManifest("manifest_missing".to_string()));
    };
    let manifest = BundleManifest::from_json(raw)?;
    if manifest.game_id != expected_game_id {
        return Err(HandoffError::BadManifest("game_id_mismatch".to_string()));
    }
    Ok(manifest)
}

/// Synchronously copies a granted bundle stream into `request.dest_dir`, verifies exact byte
/// length and SHA-256, atomically renames into the inbox, and returns [`ReceiveEvent::Verified`].
///
/// Partial files are removed if verification or IO fails.
pub fn import_bundle_stream<R: Read>(
    reader: R,
    request: &ImportRequest<'_>,
) -> Result<ReceiveEvent, HandoffError> {
    let manifest = validate_import_manifest(request.manifest_json, request.expected_game_id)?;
    copy_and_verify(reader, manifest, request.dest_dir, None)
}

/// Copies and verifies a granted bundle stream on a background thread, returning a
/// [`ReceiveHandle`] that emits [`ReceiveEvent::Progress`] and [`ReceiveEvent::Verified`] (or
/// [`ReceiveEvent::Failed`]).
///
/// Manifest and `game_id` validation happen synchronously before spawning the thread, so invalid
/// intents fail immediately without creating files or threads.
pub fn import_bundle_async<R: Read + Send + 'static>(
    reader: R,
    expected_game_id: &str,
    manifest_json: Option<&str>,
    dest_dir: PathBuf,
) -> Result<ReceiveHandle, HandoffError> {
    let manifest = validate_import_manifest(manifest_json, expected_game_id)?;
    fs::create_dir_all(&dest_dir)?;
    let shared = Shared::new();
    let worker_shared = Arc::clone(&shared);
    let join = std::thread::Builder::new()
        .name("regia-handoff-import".to_string())
        .spawn(
            move || match copy_and_verify(reader, manifest, &dest_dir, Some(&worker_shared)) {
                Ok(event) => worker_shared.push(event),
                Err(err) => worker_shared.push(ReceiveEvent::Failed {
                    reason: import_reason_token(&err).to_string(),
                }),
            },
        )
        .map_err(HandoffError::Io)?;
    Ok(ReceiveHandle::from_worker(shared, join))
}

/// Maps an import error to a stable lowercase reason token for [`ReceiveEvent::Failed`].
pub(crate) fn import_reason_token(err: &HandoffError) -> &'static str {
    match err {
        HandoffError::BadManifest(detail) if detail == "manifest_missing" => "manifest_missing",
        HandoffError::BadManifest(detail) if detail == "game_id_mismatch" => "game_id_mismatch",
        HandoffError::BadManifest(_) => "bad_manifest",
        HandoffError::HashMismatch => "hash_mismatch",
        HandoffError::Cancelled => "cancelled",
        HandoffError::Io(_) => "io",
        _ => "protocol",
    }
}

fn copy_and_verify<R: Read>(
    mut reader: R,
    manifest: BundleManifest,
    dest_dir: &Path,
    shared: Option<&Shared>,
) -> Result<ReceiveEvent, HandoffError> {
    fs::create_dir_all(dest_dir)?;
    let part = dest_dir.join(format!("{}.regia-part", manifest.name));
    let bits = dest_dir.join(format!("{}.regia-bits", manifest.name));
    let final_path = dest_dir.join(&manifest.name);
    manifest.refuse_empty_over(&final_path)?;

    // The import overwrites the partial of a paused transfer, so its bitmap goes first.
    match fs::remove_file(&bits) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    let result = stream_to_part(&mut reader, &part, &manifest, shared);
    if let Err(err) = result {
        let _ = fs::remove_file(&part);
        return Err(err);
    }

    fs::rename(&part, &final_path)?;
    Ok(ReceiveEvent::Verified {
        path: final_path,
        manifest: Box::new(manifest),
    })
}

fn stream_to_part<R: Read>(
    reader: &mut R,
    part: &Path,
    manifest: &BundleManifest,
    shared: Option<&Shared>,
) -> Result<(), HandoffError> {
    let mut file = File::create(part)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut written = 0u64;
    let mut last_reported = 0u64;

    loop {
        if let Some(shared) = shared
            && shared.cancel.load(Ordering::Acquire)
        {
            return Err(HandoffError::Cancelled);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        let n64 = u64::try_from(n).map_err(|_| HandoffError::Protocol("read".to_string()))?;
        let next = written.saturating_add(n64);
        if next > manifest.size {
            return Err(HandoffError::HashMismatch);
        }
        file.write_all(&buf[..n])?;
        ctx.update(&buf[..n]);
        written = next;

        if let Some(shared) = shared
            && (written.saturating_sub(last_reported) >= PROGRESS_STEP_BYTES || written == manifest.size)
        {
            last_reported = written;
            shared.push(ReceiveEvent::Progress {
                received: written,
                total: manifest.size,
            });
        }
    }

    if written != manifest.size {
        return Err(HandoffError::HashMismatch);
    }
    file.sync_all()?;
    drop(file);

    let got = encode_hex(ctx.finish().as_ref());
    if !got.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(HandoffError::HashMismatch);
    }
    Ok(())
}
