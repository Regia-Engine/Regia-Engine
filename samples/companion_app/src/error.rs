// SPDX-License-Identifier: MIT-0
//! Error types and stable protocol reason tokens for Regia Companion (ADR-16863).

use thiserror::Error;

/// Recoverable errors produced by the companion app's transfer, catalog, storage, and hand-off
/// flows.
#[derive(Debug, Error)]
pub enum CompanionError {
    /// Caller or agent supplied an invalid parameter or URI.
    #[error("bad parameters: {0}")]
    BadParams(String),
    /// A transfer or scan is already running.
    #[error("a transfer is already active")]
    Busy,
    /// An action expected a verified staged bundle, but none is pending.
    #[error("no verified bundle is waiting for hand-off")]
    NoPendingBundle,
    /// Resume was requested without a paused or interrupted transfer.
    #[error("no paused transfer is available to resume")]
    NoPausedTransfer,
    /// The manifest does not name a target package id for the active platform.
    #[error("manifest does not specify a target package id")]
    TargetPackageMissing,
    /// Handing the verified bundle to the target game failed.
    #[error("bundle hand-off failed: {0}")]
    HandoffFailed(String),
    /// Clearing cache while a transfer is actively writing partial files is refused.
    #[error("cannot clear cache while a transfer is active")]
    TransferActive,
    /// Underlying `regia_handoff` error.
    #[error("handoff error: {0}")]
    Handoff(#[from] regia_handoff::HandoffError),
    /// Filesystem I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON persistence error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl CompanionError {
    /// Stable lowercase ASCII reason token for logs and `companion.*` agent error payloads.
    #[must_use]
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::BadParams(_) => "companion_bad_params",
            Self::Busy => "companion_busy",
            Self::NoPendingBundle => "companion_no_pending_bundle",
            Self::NoPausedTransfer => "companion_no_paused_transfer",
            Self::TargetPackageMissing => "companion_target_package_missing",
            Self::HandoffFailed(_) => "companion_handoff_failed",
            Self::TransferActive => "companion_transfer_active",
            Self::Handoff(err) => match err {
                regia_handoff::HandoffError::Expired => "companion_expired",
                regia_handoff::HandoffError::Busy => "companion_busy",
                regia_handoff::HandoffError::NotRunning => "companion_not_running",
                regia_handoff::HandoffError::Io(_) => "companion_io",
                _ => "companion_bad_params",
            },
            Self::Io(_) | Self::Json(_) => "companion_io",
        }
    }
}
