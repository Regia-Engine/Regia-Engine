// SPDX-License-Identifier: MIT-0
//! Platform seam for Regia Companion (`docs/04-conventions.md` § 8, ADR-16863).
//!
//! All OS-specific staging directories, QR scanner glue, and bundle hand-off delivery (Android
//! `FileProvider` + `IMPORT_BUNDLE`, iOS `.regiabundle` share sheet, desktop test sink) live in
//! `platform/<os>.rs`.

use std::path::PathBuf;

use regia_handoff::BundleManifest;

use crate::error::CompanionError;

#[cfg(target_os = "android")]
mod android;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod desktop;
#[cfg(target_os = "ios")]
mod ios;

/// Verified bundle ready to be handed to the target Regia game.
#[derive(Debug, Clone)]
pub struct ForwardRequest {
    /// Path to the verified plaintext bundle inside the companion's own staging directory.
    pub bundle_path: PathBuf,
    /// Companion's app-private staging directory (used to pack `.regiabundle` on iOS).
    pub staging_dir: PathBuf,
    /// Verified `regia-bundle/1` manifest.
    pub manifest: BundleManifest,
    /// Resolved target package identifier (`manifest.packages.<os>` or fallback).
    pub target_package: String,
}

/// Progress or completion reported by a [`BundleForwarder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardOutcome {
    /// Platform UI (Android intent activity or iOS share sheet) is currently open.
    InFlight {
        /// Optional temporary `.regiabundle` container path created for iOS sharing.
        container_path: Option<PathBuf>,
    },
    /// The target game confirmed import; the companion should delete the staged bundle now.
    Confirmed {
        /// Human-readable summary shown on the hand-off result screen.
        detail: String,
    },
    /// The bundle was handed off, but the OS could not report an explicit completion signal;
    /// keep the staged file until the player confirms import.
    AwaitingConfirmation {
        /// Human-readable guidance shown on the hand-off result screen.
        detail: String,
        /// Optional packed `.regiabundle` path to delete on confirmation.
        container_path: Option<PathBuf>,
    },
    /// The player dismissed the platform hand-off UI; keep the staged bundle.
    Cancelled,
    /// Handing the bundle to the target game failed; keep the staged bundle for retry.
    Failed {
        /// Stable failure reason token or OS message.
        reason: String,
    },
}

/// Strategy that hands a verified bundle file from the companion to the target game.
pub trait BundleForwarder: Send + Sync {
    /// Button label shown on the Hand-off Result screen (US English).
    fn action_label(&self) -> &'static str;

    /// Begins handing off `req` to the target game.
    fn start(&mut self, req: &ForwardRequest) -> Result<ForwardOutcome, CompanionError>;

    /// Polls for completion of an [`ForwardOutcome::InFlight`] hand-off.
    fn poll(&mut self) -> Option<ForwardOutcome>;

    /// Resets any platform state after a hand-off finishes or is cleared.
    fn reset(&mut self);
}

/// Event yielded when polling the platform QR scanner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScannerPollEvent {
    /// A pairing QR string was captured.
    Scanned(String),
    /// Camera scanning is unavailable or denied; switch to manual code entry.
    FallbackManual {
        /// Human-readable explanation.
        reason: String,
    },
    /// The player cancelled the scanner.
    Cancelled,
    /// The scanner reported an error.
    Failed {
        /// Error detail.
        reason: String,
    },
}

/// Platform QR scanner state handle wrapping `regia_handoff::platform`.
pub struct QrScanner {
    #[cfg(target_os = "ios")]
    pending: std::sync::Arc<std::sync::Mutex<Option<ScannerPollEvent>>>,
    #[cfg(not(target_os = "ios"))]
    pending: Option<ScannerPollEvent>,
    scanning: bool,
}

impl Default for QrScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl QrScanner {
    /// Creates an idle scanner handle.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "ios")]
            pending: std::sync::Arc::new(std::sync::Mutex::new(None)),
            #[cfg(not(target_os = "ios"))]
            pending: None,
            scanning: false,
        }
    }

    /// True while the native scanner UI is currently active.
    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scanning
    }

    /// Launches the platform QR scanner (`regia_handoff::platform`), or queues
    /// [`ScannerPollEvent::FallbackManual`] when the platform has no camera scanner.
    pub fn start(&mut self) -> Result<(), CompanionError> {
        #[cfg(target_os = "android")]
        {
            android::start_qr_scan()?;
            self.scanning = true;
            self.pending = None;
            Ok(())
        }
        #[cfg(target_os = "ios")]
        {
            ios::start_qr_scan(&self.pending)?;
            self.scanning = true;
            Ok(())
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.scanning = false;
            self.pending = Some(ScannerPollEvent::FallbackManual {
                reason: "No camera scanner on desktop; enter a pairing URI or 64-hex key.".to_owned(),
            });
            Ok(())
        }
    }

    /// Polls for a completed scan, cancellation, fallback, or error.
    pub fn poll(&mut self) -> Option<ScannerPollEvent> {
        #[cfg(target_os = "android")]
        {
            if let Some(ev) = self.pending.take() {
                self.scanning = false;
                return Some(ev);
            }
            if !self.scanning {
                return None;
            }
            let ev = android::poll_qr_scan();
            if ev.is_some() {
                self.scanning = false;
            }
            ev
        }
        #[cfg(target_os = "ios")]
        {
            let ev = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if ev.is_some() {
                self.scanning = false;
            }
            ev
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.scanning = false;
            self.pending.take()
        }
    }

    /// Cancels/resets local scanner tracking.
    pub fn reset(&mut self) {
        self.scanning = false;
        #[cfg(target_os = "android")]
        {
            self.pending = None;
            android::reset_qr_scan();
        }
        #[cfg(target_os = "ios")]
        {
            *self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.pending = None;
        }
    }
}

/// Resolves the companion app's app-private data directory (which holds `games.json` and the
/// `handoff/` staging subdirectory).
pub fn default_data_dir() -> Result<PathBuf, CompanionError> {
    #[cfg(target_os = "android")]
    {
        android::default_data_dir()
    }
    #[cfg(target_os = "ios")]
    {
        ios::default_data_dir()
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::default_data_dir()
    }
}

/// Builds the active platform's default [`BundleForwarder`].
#[must_use]
pub fn default_forwarder(desktop_sink_dir: Option<PathBuf>) -> Box<dyn BundleForwarder> {
    #[cfg(target_os = "android")]
    {
        let _ = desktop_sink_dir;
        Box::new(android::AndroidIntentForwarder::new())
    }
    #[cfg(target_os = "ios")]
    {
        let _ = desktop_sink_dir;
        Box::new(ios::IosShareSheetForwarder::new())
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        Box::new(desktop::DesktopSinkForwarder::new(desktop_sink_dir, false))
    }
}

/// Reads an optional pairing URI passed at app launch (Android intent extra or iOS open-URL).
#[must_use]
pub fn take_launch_pairing_uri() -> Option<String> {
    #[cfg(target_os = "android")]
    {
        android::launch_pairing_uri()
    }
    #[cfg(target_os = "ios")]
    {
        ios::take_inbound_pairing_uri()
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        None
    }
}

/// The outcome of a share sheet that closed after the player picked `activity`. The system reports that the file was
/// passed on, not that the game imported it, so the staged file stays until the player confirms.
#[cfg(any(target_os = "ios", test))]
fn shared_outcome(activity: Option<&str>, container: PathBuf) -> ForwardOutcome {
    let via = activity.unwrap_or("the share sheet");
    ForwardOutcome::AwaitingConfirmation {
        detail: format!(
            "Shared .regiabundle via {via}. Confirm once the game reports that the import is complete."
        ),
        container_path: Some(container),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_bundle_stays_until_the_player_confirms() {
        for activity in [None, Some("com.example.game")] {
            let ForwardOutcome::AwaitingConfirmation { container_path, .. } =
                shared_outcome(activity, PathBuf::from("a.regiabundle"))
            else {
                panic!("the share sheet does not confirm an import");
            };
            assert_eq!(container_path, Some(PathBuf::from("a.regiabundle")));
        }
    }
}
