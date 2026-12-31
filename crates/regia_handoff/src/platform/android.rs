// SPDX-License-Identifier: MPL-2.0
//! Android platform glue for companion handoff (`regia_platform::handoff`, ADR-16558).

use std::path::{Path, PathBuf};

use regia_platform::handoff as jni_bridge;

use super::{OutboundSendSnapshot, OutboundSendStatus, PendingImport, ScannerSnapshot, ScannerStatus};
use crate::error::HandoffError;

pub(super) fn app_inbox_dir() -> Option<PathBuf> {
    jni_bridge::inbox_dir()
}

pub(super) fn start_qr_scan() -> Result<(), HandoffError> {
    jni_bridge::start_code_scanner().map_err(|err| HandoffError::Protocol(err.to_string()))
}

pub(super) fn poll_qr_scan() -> ScannerSnapshot {
    let state = match jni_bridge::scanner_state() {
        Ok(jni_bridge::ScannerState::Idle) => ScannerStatus::Idle,
        Ok(jni_bridge::ScannerState::Scanning) => ScannerStatus::Scanning,
        Ok(jni_bridge::ScannerState::Scanned) => ScannerStatus::Scanned,
        Ok(jni_bridge::ScannerState::Cancelled) => ScannerStatus::Cancelled,
        Ok(jni_bridge::ScannerState::Failed) => ScannerStatus::Failed,
        Err(_) => ScannerStatus::Unavailable,
    };
    let error = if state == ScannerStatus::Failed {
        jni_bridge::scanner_error().ok().flatten()
    } else {
        None
    };
    ScannerSnapshot { state, error }
}

pub(super) fn take_qr_scan_result() -> Option<String> {
    jni_bridge::take_scanned_code().ok().flatten()
}

pub(super) fn reset_qr_scan() {
    let _ = jni_bridge::reset_scanner();
}

pub(super) fn take_pending_import() -> Option<PendingImport> {
    jni_bridge::take_import_intent()
        .ok()
        .flatten()
        .map(|intent| PendingImport {
            uri: intent.uri,
            manifest_json: intent.manifest_json,
        })
}

pub(super) fn open_import_stream(uri: &str) -> Result<std::fs::File, HandoffError> {
    jni_bridge::open_content_uri(uri).map_err(|err| HandoffError::Io(std::io::Error::other(err.to_string())))
}

pub(super) fn send_android_bundle(
    target_package: &str,
    file_path: &Path,
    manifest_json: &str,
) -> Result<(), HandoffError> {
    let path_str = file_path.to_str().ok_or_else(|| {
        HandoffError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "non-UTF-8 bundle path",
        ))
    })?;
    jni_bridge::send_bundle_intent(target_package, path_str, manifest_json)
        .map_err(|err| HandoffError::Protocol(err.to_string()))
}

pub(super) fn poll_android_send() -> OutboundSendSnapshot {
    let state = match jni_bridge::send_bundle_state() {
        Ok(jni_bridge::SendBundleState::Idle) => OutboundSendStatus::Idle,
        Ok(jni_bridge::SendBundleState::Sending) => OutboundSendStatus::Sending,
        Ok(jni_bridge::SendBundleState::Confirmed) => OutboundSendStatus::Confirmed,
        Ok(jni_bridge::SendBundleState::AwaitingConfirmation) => OutboundSendStatus::AwaitingConfirmation,
        Ok(jni_bridge::SendBundleState::Failed) => OutboundSendStatus::Failed,
        Err(_) => OutboundSendStatus::Unavailable,
    };
    let error = if state == OutboundSendStatus::Failed {
        jni_bridge::send_bundle_error().ok().flatten()
    } else {
        None
    };
    OutboundSendSnapshot { state, error }
}

pub(super) fn reset_android_send() {
    let _ = jni_bridge::reset_send_bundle();
}
