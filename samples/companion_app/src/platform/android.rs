// SPDX-License-Identifier: MIT-0
//! Android platform backend for Regia Companion (ADR-16863):
//! - Google Code Scanner via `regia_handoff::platform` (no `CAMERA` permission);
//! - App-private staging under `<internal_data_path>/handoff` (exposed read-only via FileProvider);
//! - Outbound explicit `org.regiaengine.companion.IMPORT_BUNDLE` intent with `FileProvider` URI,
//!   `EXTRA_MANIFEST`, and `FLAG_GRANT_READ_URI_PERMISSION`.

use std::path::PathBuf;

use regia_handoff::{OutboundSendStatus, ScannerStatus};

use super::{BundleForwarder, ForwardOutcome, ForwardRequest, ScannerPollEvent};
use crate::error::CompanionError;

pub(super) fn default_data_dir() -> Result<PathBuf, CompanionError> {
    if let Some(user) = regia::platform::paths::user_dir() {
        std::fs::create_dir_all(&user)?;
        return Ok(user);
    }
    let fallback = std::env::temp_dir().join("regia-companion");
    std::fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

pub(super) fn start_qr_scan() -> Result<(), CompanionError> {
    regia_handoff::platform::start_qr_scan()?;
    Ok(())
}

pub(super) fn poll_qr_scan() -> Option<ScannerPollEvent> {
    if let Some(uri) = regia_handoff::platform::take_qr_scan_result() {
        return Some(ScannerPollEvent::Scanned(uri));
    }
    let snap = regia_handoff::platform::poll_qr_scan();
    match snap.state {
        ScannerStatus::Cancelled => {
            regia_handoff::platform::reset_qr_scan();
            Some(ScannerPollEvent::Cancelled)
        }
        ScannerStatus::Failed => {
            let reason = snap.error.unwrap_or_else(|| "scan_failed".to_owned());
            regia_handoff::platform::reset_qr_scan();
            Some(ScannerPollEvent::Failed { reason })
        }
        ScannerStatus::Unavailable => Some(ScannerPollEvent::FallbackManual {
            reason: "Google Code Scanner unavailable; enter the pairing code manually.".to_owned(),
        }),
        ScannerStatus::Idle | ScannerStatus::Scanning | ScannerStatus::Scanned => None,
    }
}

pub(super) fn reset_qr_scan() {
    regia_handoff::platform::reset_qr_scan();
}

pub(super) fn launch_pairing_uri() -> Option<String> {
    regia::platform::launch_intent_string_extra("companion_uri")
        .or_else(|| regia::platform::launch_intent_string_extra("handoff_uri"))
}

/// Hands a staged bundle to the target Android game using an explicit `IMPORT_BUNDLE` intent,
/// a `FileProvider` content URI, `EXTRA_MANIFEST`, and `FLAG_GRANT_READ_URI_PERMISSION`.
pub(super) struct AndroidIntentForwarder {
    in_flight: bool,
}

impl AndroidIntentForwarder {
    pub(super) fn new() -> Self {
        Self { in_flight: false }
    }
}

impl BundleForwarder for AndroidIntentForwarder {
    fn action_label(&self) -> &'static str {
        "Send to Game"
    }

    fn start(&mut self, req: &ForwardRequest) -> Result<ForwardOutcome, CompanionError> {
        let pkg = if !req.manifest.packages.android.trim().is_empty() {
            req.manifest.packages.android.trim()
        } else {
            req.target_package.trim()
        };
        if pkg.is_empty() {
            return Err(CompanionError::TargetPackageMissing);
        }
        let manifest_json = req.manifest.to_json()?;
        regia_handoff::platform::reset_android_send();
        regia_handoff::platform::send_android_bundle(pkg, &req.bundle_path, &manifest_json)?;
        self.in_flight = true;
        Ok(ForwardOutcome::InFlight { container_path: None })
    }

    fn poll(&mut self) -> Option<ForwardOutcome> {
        if !self.in_flight {
            return None;
        }
        let snap = regia_handoff::platform::poll_android_send();
        match snap.state {
            OutboundSendStatus::Confirmed => {
                self.in_flight = false;
                regia_handoff::platform::reset_android_send();
                Some(ForwardOutcome::Confirmed {
                    detail: "Game confirmed import via IMPORT_BUNDLE.".to_owned(),
                })
            }
            OutboundSendStatus::AwaitingConfirmation => {
                self.in_flight = false;
                regia_handoff::platform::reset_android_send();
                Some(ForwardOutcome::AwaitingConfirmation {
                    detail: "Opened game with IMPORT_BUNDLE read grant. Confirm once the game reports import complete."
                        .to_owned(),
                    container_path: None,
                })
            }
            OutboundSendStatus::Failed => {
                self.in_flight = false;
                regia_handoff::platform::reset_android_send();
                Some(ForwardOutcome::Failed {
                    reason: snap.error.unwrap_or_else(|| "intent_failed".to_owned()),
                })
            }
            OutboundSendStatus::Unavailable => {
                self.in_flight = false;
                Some(ForwardOutcome::Failed {
                    reason: "android_send_unavailable".to_owned(),
                })
            }
            OutboundSendStatus::Idle | OutboundSendStatus::Sending => None,
        }
    }

    fn reset(&mut self) {
        self.in_flight = false;
        regia_handoff::platform::reset_android_send();
    }
}
