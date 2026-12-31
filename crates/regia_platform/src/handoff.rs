// SPDX-License-Identifier: MPL-2.0
//! Android companion handoff JNI bridge (spec 146, ADR-16558).
//!
//! Calls the generated `RegiaActivity` helpers for the Google Code Scanner (`play-services-code-scanner`,
//! no `CAMERA` permission) and inbound `org.regiaengine.companion.IMPORT_BUNDLE` intents. On non-Android
//! targets every call returns [`ServiceError::Unsupported`].

use std::path::PathBuf;

use crate::services::ServiceError;

/// Android intent action for cross-app bundle handoff from Regia Companion.
pub const IMPORT_BUNDLE_ACTION: &str = "org.regiaengine.companion.IMPORT_BUNDLE";

/// String extra carrying the `regia-bundle/1` manifest JSON on an [`IMPORT_BUNDLE_ACTION`] intent.
pub const EXTRA_MANIFEST: &str = "org.regiaengine.companion.EXTRA_MANIFEST";

/// State of the platform QR code scanner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScannerState {
    /// No scan is in flight.
    #[default]
    Idle,
    /// The platform scanner UI is active.
    Scanning,
    /// A QR payload was captured and awaits [`take_scanned_code`].
    Scanned,
    /// The player cancelled the scanner.
    Cancelled,
    /// The scanner reported an error (see [`scanner_error`]).
    Failed,
}

impl ScannerState {
    /// Maps the integer state code returned by `RegiaActivity.regiaHandoffScanState()`.
    #[must_use]
    pub const fn from_code(code: i32) -> Self {
        match code {
            1 => Self::Scanning,
            2 => Self::Scanned,
            3 => Self::Cancelled,
            4 => Self::Failed,
            _ => Self::Idle,
        }
    }

    /// Stable lowercase state label for agent responses and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Scanning => "scanning",
            Self::Scanned => "scanned",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// One queued inbound `org.regiaengine.companion.IMPORT_BUNDLE` intent captured by `RegiaActivity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingImportIntent {
    /// `content://` URI from `Intent.getData()` or `ClipData` (empty if the sender omitted one).
    pub uri: String,
    /// Raw manifest JSON from [`EXTRA_MANIFEST`], or `None` when omitted.
    pub manifest_json: Option<String>,
}

/// State of an outbound `IMPORT_BUNDLE` intent sent by Regia Companion via `FileProvider`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SendBundleState {
    /// No outbound handoff intent is active.
    #[default]
    Idle,
    /// The explicit `IMPORT_BUNDLE` intent has been launched and awaits the target activity result.
    Sending,
    /// The target game explicitly confirmed import (`RESULT_OK`).
    Confirmed,
    /// The target game opened in the foreground without returning `RESULT_OK`; keep the staged
    /// bundle until the player confirms import.
    AwaitingConfirmation,
    /// Launching the explicit intent or resolving the `FileProvider` URI failed.
    Failed,
}

impl SendBundleState {
    /// Maps the integer state code returned by `RegiaActivity.regiaHandoffSendState()`.
    #[must_use]
    pub const fn from_code(code: i32) -> Self {
        match code {
            1 => Self::Sending,
            2 => Self::Confirmed,
            3 => Self::AwaitingConfirmation,
            4 => Self::Failed,
            _ => Self::Idle,
        }
    }

    /// Stable lowercase token for agent status payloads and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Sending => "sending",
            Self::Confirmed => "confirmed",
            Self::AwaitingConfirmation => "awaiting_confirmation",
            Self::Failed => "failed",
        }
    }
}

/// App-private inbox directory (`<internal_data_path>/inbox`, i.e. `files/inbox/` on Android).
#[must_use]
pub fn inbox_dir() -> Option<PathBuf> {
    crate::paths::user_dir().map(|dir| dir.join("inbox"))
}

/// Launches the Google Code Scanner UI on the Android activity (no `CAMERA` permission required).
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn start_code_scanner() -> Result<(), ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_start_scan()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Polls the current scanner state from the Android activity.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn scanner_state() -> Result<ScannerState, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_scan_state().map(ScannerState::from_code)
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Takes a completed QR payload string from the Android activity and resets scanner state to idle.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn take_scanned_code() -> Result<Option<String>, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_take_scan_result()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Reads the last scanner error message from the Android activity, if any.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn scanner_error() -> Result<Option<String>, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_scan_error()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Resets a terminal scanner state back to [`ScannerState::Idle`].
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn reset_scanner() -> Result<(), ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_reset_scan()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Dequeues the next inbound [`IMPORT_BUNDLE_ACTION`] intent captured by `RegiaActivity`.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn take_import_intent() -> Result<Option<PendingImportIntent>, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_take_import_intent()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Opens a granted Android `content://` URI read-only and returns an owned [`std::fs::File`].
///
/// # Errors
/// Not Android, permission denied, missing content, or JNI failure.
pub fn open_content_uri(uri: &str) -> Result<std::fs::File, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_open_content_uri(uri)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = uri;
        Err(unsupported())
    }
}

/// Sends a verified bundle file staged inside the companion's `FileProvider` directory to
/// `target_package` using an explicit [`IMPORT_BUNDLE_ACTION`] intent, a `FileProvider` content
/// URI, [`EXTRA_MANIFEST`], and `FLAG_GRANT_READ_URI_PERMISSION`.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn send_bundle_intent(
    target_package: &str,
    file_path: &str,
    manifest_json: &str,
) -> Result<(), ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_send_bundle(target_package, file_path, manifest_json)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (target_package, file_path, manifest_json);
        Err(unsupported())
    }
}

/// Polls the current outbound bundle-send state from the Android activity.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn send_bundle_state() -> Result<SendBundleState, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_send_state().map(SendBundleState::from_code)
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Reads the last outbound bundle-send error message from the Android activity, if any.
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn send_bundle_error() -> Result<Option<String>, ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_send_error()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

/// Resets the outbound bundle-send state on the Android activity back to [`SendBundleState::Idle`].
///
/// # Errors
/// Not Android, or the JNI bridge failed.
pub fn reset_send_bundle() -> Result<(), ServiceError> {
    #[cfg(target_os = "android")]
    {
        crate::platform::handoff_reset_send()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(unsupported())
    }
}

#[cfg(not(target_os = "android"))]
fn unsupported() -> ServiceError {
    ServiceError::Unsupported("Android companion handoff bridge is Android-only")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_state_codes_map_deterministically() {
        assert_eq!(ScannerState::from_code(0), ScannerState::Idle);
        assert_eq!(ScannerState::from_code(1), ScannerState::Scanning);
        assert_eq!(ScannerState::from_code(2), ScannerState::Scanned);
        assert_eq!(ScannerState::from_code(3), ScannerState::Cancelled);
        assert_eq!(ScannerState::from_code(4), ScannerState::Failed);
        assert_eq!(ScannerState::from_code(-1), ScannerState::Idle);
        assert_eq!(ScannerState::from_code(99), ScannerState::Idle);
        assert_eq!(ScannerState::Idle.as_str(), "idle");
        assert_eq!(ScannerState::Scanning.as_str(), "scanning");
        assert_eq!(ScannerState::Scanned.as_str(), "scanned");
        assert_eq!(ScannerState::Cancelled.as_str(), "cancelled");
        assert_eq!(ScannerState::Failed.as_str(), "failed");
    }

    #[test]
    fn send_bundle_state_codes_map_deterministically() {
        assert_eq!(SendBundleState::from_code(0), SendBundleState::Idle);
        assert_eq!(SendBundleState::from_code(1), SendBundleState::Sending);
        assert_eq!(SendBundleState::from_code(2), SendBundleState::Confirmed);
        assert_eq!(
            SendBundleState::from_code(3),
            SendBundleState::AwaitingConfirmation
        );
        assert_eq!(SendBundleState::from_code(4), SendBundleState::Failed);
        assert_eq!(SendBundleState::from_code(99), SendBundleState::Idle);
        assert_eq!(SendBundleState::Idle.as_str(), "idle");
        assert_eq!(SendBundleState::Sending.as_str(), "sending");
        assert_eq!(SendBundleState::Confirmed.as_str(), "confirmed");
        assert_eq!(
            SendBundleState::AwaitingConfirmation.as_str(),
            "awaiting_confirmation"
        );
        assert_eq!(SendBundleState::Failed.as_str(), "failed");
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn non_android_calls_report_unsupported() {
        assert!(matches!(start_code_scanner(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(scanner_state(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(take_scanned_code(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(scanner_error(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(reset_scanner(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(take_import_intent(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(
            open_content_uri("content://example/bundle"),
            Err(ServiceError::Unsupported(_))
        ));
        assert!(matches!(
            send_bundle_intent("org.example.game", "/tmp/b.bin", "{}"),
            Err(ServiceError::Unsupported(_))
        ));
        assert!(matches!(send_bundle_state(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(send_bundle_error(), Err(ServiceError::Unsupported(_))));
        assert!(matches!(reset_send_bundle(), Err(ServiceError::Unsupported(_))));
    }
}
