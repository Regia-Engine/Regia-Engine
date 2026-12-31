// SPDX-License-Identifier: MPL-2.0
//! Embeddable game-side handoff receiver (spec 146, ADR-16558).
//!
//! Holds no window or GPU handles so an active LAN transfer or `IMPORT_BUNDLE` copy survives
//! Android surface pause/resume cycles intact.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::error::HandoffError;
use crate::import::{import_bundle_async, import_reason_token, validate_import_manifest};
use crate::payload::PairingPayload;
use crate::platform::{self, InboxEntry, PendingImport, ScannerSnapshot};
use crate::receiver::{BundleReceiver, DEFAULT_RECONNECT_WINDOW, ReceiveEvent, ReceiveHandle};

/// Embeddable receiver a game stores in an ECS resource (or app state).
///
/// Supports three input paths into the same app-private inbox (`files/inbox/` on Android), all
/// raising the same [`ReceiveEvent::Verified`] event:
/// 1. Platform QR code scan (`start_qr_scan` -> Google Code Scanner on Android, no `CAMERA` permission).
/// 2. Manual typed 64-hex key over mDNS (`start_typed_code`) or explicit pairing URI (`start_uri`).
/// 3. Inbound `org.regiaengine.companion.IMPORT_BUNDLE` intents from Regia Companion.
pub struct EmbeddableReceiver {
    game_id: String,
    inbox_dir: PathBuf,
    active: Option<ReceiveHandle>,
    queued: Vec<ReceiveEvent>,
    reconnect_window: Duration,
}

impl EmbeddableReceiver {
    /// Creates a receiver targeting `game_id` and writing into `inbox_dir`.
    #[must_use]
    pub fn new(game_id: impl Into<String>, inbox_dir: PathBuf) -> Self {
        Self {
            game_id: game_id.into(),
            inbox_dir,
            active: None,
            queued: Vec::new(),
            reconnect_window: DEFAULT_RECONNECT_WINDOW,
        }
    }

    /// Creates a receiver using the platform's app-private inbox (`files/inbox/` on Android),
    /// creating the directory if needed.
    pub fn for_android(game_id: impl Into<String>) -> Result<Self, HandoffError> {
        let inbox = platform::ensure_app_inbox_dir()?;
        Ok(Self::new(game_id, inbox))
    }

    /// Overrides the mid-transfer reconnect window for transient Wi-Fi drops.
    pub fn set_reconnect_window(&mut self, window: Duration) {
        self.reconnect_window = window;
    }

    /// Launches the platform QR scanner (Google Code Scanner on Android).
    pub fn start_qr_scan(&mut self) -> Result<(), HandoffError> {
        if self.active.is_some() {
            return Err(HandoffError::Busy);
        }
        platform::start_qr_scan()
    }

    /// Starts pulling a bundle described by `uri`, refusing mismatched game ids or expired keys.
    pub fn start_uri(&mut self, uri: &str) -> Result<(), HandoffError> {
        if self.active.is_some() {
            return Err(HandoffError::Busy);
        }
        let payload = PairingPayload::parse(uri)?;
        if payload.game_id != self.game_id {
            return Err(HandoffError::BadManifest("game_id_mismatch".to_string()));
        }
        if payload.expired(SystemTime::now()) {
            return Err(HandoffError::Expired);
        }
        std::fs::create_dir_all(&self.inbox_dir)?;
        let handle = BundleReceiver::start_resilient(payload, &self.inbox_dir, self.reconnect_window)?;
        self.active = Some(handle);
        Ok(())
    }

    /// Manual fallback: discovers a matching LAN listener for this game over mDNS and pulls the
    /// bundle using the typed 64-hex key.
    pub fn start_typed_code(&mut self, key_hex: &str) -> Result<(), HandoffError> {
        if self.active.is_some() {
            return Err(HandoffError::Busy);
        }
        std::fs::create_dir_all(&self.inbox_dir)?;
        let handle = BundleReceiver::start_typed_resilient(
            key_hex,
            &self.game_id,
            &self.inbox_dir,
            self.reconnect_window,
        )?;
        self.active = Some(handle);
        Ok(())
    }

    /// Routes one scanned QR payload string, starting a receive or queueing [`ReceiveEvent::Failed`].
    pub fn handle_scanned_uri(&mut self, uri: &str) {
        if let Err(err) = self.start_uri(uri) {
            self.queued.push(ReceiveEvent::Failed {
                reason: scan_failure_reason(&err).to_string(),
            });
        }
    }

    /// Processes one inbound `IMPORT_BUNDLE` intent using `open_uri` to open the content stream.
    ///
    /// Manifest presence, schema validation, and `game_id` matching run before `open_uri` is
    /// called, so refused intents never touch the content provider. A URI that is not `content://`
    /// fails with reason `protocol`.
    pub fn handle_import_intent<R, F>(&mut self, pending: PendingImport, open_uri: F)
    where
        R: Read + Send + 'static,
        F: FnOnce(&str) -> Result<R, HandoffError>,
    {
        if self.active.is_some() {
            self.queued.push(ReceiveEvent::Failed {
                reason: "busy".to_string(),
            });
            return;
        }
        if let Err(err) = validate_import_manifest(pending.manifest_json.as_deref(), &self.game_id) {
            self.queued.push(ReceiveEvent::Failed {
                reason: import_reason_token(&err).to_string(),
            });
            return;
        }
        if pending.uri.trim().is_empty() {
            self.queued.push(ReceiveEvent::Failed {
                reason: "uri_missing".to_string(),
            });
            return;
        }
        let reader = match platform::require_content_uri(&pending.uri).and_then(|()| open_uri(&pending.uri)) {
            Ok(reader) => reader,
            Err(err) => {
                self.queued.push(ReceiveEvent::Failed {
                    reason: import_reason_token(&err).to_string(),
                });
                return;
            }
        };
        match import_bundle_async(
            reader,
            &self.game_id,
            pending.manifest_json.as_deref(),
            self.inbox_dir.clone(),
        ) {
            Ok(handle) => self.active = Some(handle),
            Err(err) => self.queued.push(ReceiveEvent::Failed {
                reason: import_reason_token(&err).to_string(),
            }),
        }
    }

    /// Polls the platform scanner, inbound `IMPORT_BUNDLE` queue, and active transfer.
    ///
    /// Intended to be called once per frame; emits a `handoff.embed_poll` tracing span.
    pub fn poll(&mut self) -> Vec<ReceiveEvent> {
        let span = tracing::debug_span!("handoff.embed_poll");
        let _enter = span.enter();

        if self.active.is_none()
            && let Some(uri) = platform::take_qr_scan_result()
        {
            self.handle_scanned_uri(&uri);
        }

        if self.active.is_none()
            && let Some(pending) = platform::take_pending_import()
        {
            self.handle_import_intent(pending, platform::open_import_stream);
        }

        let mut events = std::mem::take(&mut self.queued);
        if let Some(handle) = self.active.as_ref() {
            let drained = handle.poll();
            let terminal = drained
                .iter()
                .any(|ev| matches!(ev, ReceiveEvent::Verified { .. } | ReceiveEvent::Failed { .. }));
            events.extend(drained);
            if terminal {
                self.active.take();
            }
        }
        events
    }

    /// Cancels any active transfer.
    pub fn cancel(&mut self) {
        if let Some(handle) = self.active.as_ref() {
            handle.cancel();
        }
    }

    /// `true` while a LAN receive or `IMPORT_BUNDLE` stream copy is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    /// App-private inbox directory where verified bundles land.
    #[must_use]
    pub fn inbox_dir(&self) -> &Path {
        &self.inbox_dir
    }

    /// Snapshot of the platform QR scanner state.
    #[must_use]
    pub fn scanner_snapshot(&self) -> ScannerSnapshot {
        platform::poll_qr_scan()
    }

    /// Verified bundle files currently in [`Self::inbox_dir`].
    #[must_use]
    pub fn inbox_entries(&self) -> Vec<InboxEntry> {
        platform::list_inbox(&self.inbox_dir)
    }
}

fn scan_failure_reason(err: &HandoffError) -> &'static str {
    match err {
        HandoffError::Expired => "expired",
        HandoffError::Busy => "busy",
        HandoffError::BadManifest(detail) if detail == "game_id_mismatch" => "game_id_mismatch",
        HandoffError::Io(_) => "io",
        _ => "protocol",
    }
}
