// SPDX-License-Identifier: MPL-2.0
//! Non-Android fallback for the companion handoff platform seam (ADR-16558).

use std::path::{Path, PathBuf};

use super::{OutboundSendSnapshot, OutboundSendStatus, PendingImport, ScannerSnapshot, ScannerStatus};
use crate::error::HandoffError;

pub(super) fn app_inbox_dir() -> Option<PathBuf> {
    None
}

pub(super) fn start_qr_scan() -> Result<(), HandoffError> {
    Err(HandoffError::Protocol("scanner_unavailable".to_string()))
}

pub(super) fn poll_qr_scan() -> ScannerSnapshot {
    ScannerSnapshot {
        state: ScannerStatus::Unavailable,
        error: None,
    }
}

pub(super) fn take_qr_scan_result() -> Option<String> {
    None
}

pub(super) fn reset_qr_scan() {}

pub(super) fn take_pending_import() -> Option<PendingImport> {
    None
}

pub(super) fn open_import_stream(_uri: &str) -> Result<std::fs::File, HandoffError> {
    Err(HandoffError::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "content URIs are Android-only",
    )))
}

pub(super) fn send_android_bundle(
    _target_package: &str,
    _file_path: &Path,
    _manifest_json: &str,
) -> Result<(), HandoffError> {
    Err(HandoffError::Protocol("android_send_unavailable".to_string()))
}

pub(super) fn poll_android_send() -> OutboundSendSnapshot {
    OutboundSendSnapshot {
        state: OutboundSendStatus::Unavailable,
        error: None,
    }
}

pub(super) fn reset_android_send() {}
