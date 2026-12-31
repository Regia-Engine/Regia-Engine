// SPDX-License-Identifier: MIT-0
//! iOS platform backend for Regia Companion (ADR-16863):
//! - Camera QR scanning via `regia_handoff::platform::present_qr_scanner` (AVFoundation, automatic
//!   fallback to typed code + Bonjour on Simulator or denied camera permission);
//! - App-private storage under `<Container>/Documents/` with `NSURLIsExcludedFromBackupKey = true`;
//! - Outbound hand-off packs a `.regiabundle` container (`org.regiaengine.bundle` UTType) and
//!   presents the iOS share sheet (`UIActivityViewController`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use regia_handoff::{REGIABUNDLE_EXTENSION, ShareSheetOutcome, write_regiabundle};

use super::{BundleForwarder, ForwardOutcome, ForwardRequest, ScannerPollEvent};
use crate::error::CompanionError;

pub(super) fn default_data_dir() -> Result<PathBuf, CompanionError> {
    if let Some(info) = regia_handoff::platform::default_inbox_dir()? {
        // Store `games.json` alongside the backup-excluded `Documents/inbox/` staging folder.
        let parent = info.path.parent().map_or(info.path.clone(), PathBuf::from);
        let _ = regia_handoff::platform::exclude_from_backup(&parent);
        return Ok(parent);
    }
    let fallback = std::env::temp_dir().join("regia-companion");
    std::fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

pub(super) fn start_qr_scan(pending: &Arc<Mutex<Option<ScannerPollEvent>>>) -> Result<(), CompanionError> {
    let slot = Arc::clone(pending);
    regia_handoff::platform::present_qr_scanner(move |outcome| {
        let ev = match outcome {
            regia_handoff::platform::ScanOutcome::ScannedUri(uri) => ScannerPollEvent::Scanned(uri),
            regia_handoff::platform::ScanOutcome::FallbackTypedCode => ScannerPollEvent::FallbackManual {
                reason: "Camera unavailable or denied; enter the 64-hex key to discover over Bonjour."
                    .to_owned(),
            },
            regia_handoff::platform::ScanOutcome::Cancelled => ScannerPollEvent::Cancelled,
            regia_handoff::platform::ScanOutcome::Unavailable { reason } => {
                ScannerPollEvent::FallbackManual { reason }
            }
        };
        *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ev);
    })?;
    Ok(())
}

pub(super) fn take_inbound_pairing_uri() -> Option<String> {
    regia_handoff::platform::poll_inbound_pairing_uris()
        .into_iter()
        .next()
        .and_then(|payload| payload.to_uri().ok())
}

/// Packs a verified bundle into a `.regiabundle` container (`org.regiaengine.bundle` UTType) and
/// presents the iOS share sheet so any Regia game can open and import it.
pub(super) struct IosShareSheetForwarder {
    pending: Arc<Mutex<Option<ForwardOutcome>>>,
}

impl IosShareSheetForwarder {
    pub(super) fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(None)),
        }
    }
}

impl BundleForwarder for IosShareSheetForwarder {
    fn action_label(&self) -> &'static str {
        "Open Share Sheet"
    }

    fn start(&mut self, req: &ForwardRequest) -> Result<ForwardOutcome, CompanionError> {
        let container_name = format!("{}.{REGIABUNDLE_EXTENSION}", req.manifest.name);
        let container_path = req.staging_dir.join(container_name);
        write_regiabundle(&req.manifest, &req.bundle_path, &container_path)?;
        let _ = regia_handoff::platform::exclude_from_backup(&container_path);

        let slot = Arc::clone(&self.pending);
        let packed = container_path.clone();
        regia_handoff::platform::present_bundle_share_sheet(&container_path, move |outcome| {
            let mapped = match outcome {
                ShareSheetOutcome::Completed { activity_type } => {
                    super::shared_outcome(activity_type.as_deref(), packed)
                }
                ShareSheetOutcome::Cancelled => ForwardOutcome::Cancelled,
                ShareSheetOutcome::Unavailable { reason } => ForwardOutcome::AwaitingConfirmation {
                    detail: format!("Share sheet unavailable ({reason}); .regiabundle ready."),
                    container_path: Some(packed),
                },
                ShareSheetOutcome::Failed { reason } => ForwardOutcome::Failed { reason },
            };
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mapped);
        })?;

        Ok(ForwardOutcome::InFlight {
            container_path: Some(container_path),
        })
    }

    fn poll(&mut self) -> Option<ForwardOutcome> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn reset(&mut self) {
        *self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}
