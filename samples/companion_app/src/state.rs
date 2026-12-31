// SPDX-License-Identifier: MIT-0
//! Core state machine for Regia Companion (ADR-16863).
//!
//! Uses `regia_handoff::BundleReceiver` directly (no fork of `regia_handoff`), persists the
//! local game catalog from verified manifests, tracks resume state across dropped connections,
//! hands verified bundles to the target game via the platform forwarder, and deletes staged
//! bundles only after import confirmation. Never uploads anything and collects zero data.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regia_handoff::{
    BundleManifest, BundleReceiver, DEFAULT_RECONNECT_WINDOW, PairingPayload, ReceiveEvent, ReceiveHandle,
    ReceiveRequest,
};
use serde::{Deserialize, Serialize};

use crate::catalog::{GameCatalog, GameEntry, resolve_target_package};
use crate::error::CompanionError;
use crate::platform::{self, BundleForwarder, ForwardOutcome, ForwardRequest, QrScanner, ScannerPollEvent};

/// Active top-level screen in the companion UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Screen {
    /// Game list, Scan QR CTA, and manual code fallback.
    #[default]
    Home,
    /// Active or paused LAN receive with progress bar, resume state, and cancel button.
    Receiving,
    /// Verification and hand-off status (Android `IMPORT_BUNDLE` / iOS `.regiabundle` share sheet).
    HandoffResult,
    /// Storage usage, clear cache, privacy summary, and About / Licences.
    Settings,
}

impl Screen {
    /// Stable lowercase token for agent state payloads.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Receiving => "receiving",
            Self::HandoffResult => "result",
            Self::Settings => "settings",
        }
    }
}

/// Active sub-view inside [`Screen::Settings`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSection {
    /// Storage used, Clear Cache, and Privacy overview.
    #[default]
    Overview,
    /// App metadata, Regia Engine licence, and bundled icon sha256/licence table.
    AboutLicences,
}

/// Transfer phase exposed to the UI and agent surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    /// No active transfer or pending hand-off.
    #[default]
    Idle,
    /// Platform QR scanner UI is open.
    Scanning,
    /// Connecting to a peer address or resolving mDNS.
    Connecting,
    /// Downloading and verifying sealed chunks.
    Receiving,
    /// Bundle passed SHA-256 verification and is ready to hand off to the target game.
    ReadyToForward,
    /// Platform hand-off UI (Android intent / iOS share sheet) is open.
    Forwarding,
    /// Bundle was handed off; staged file stays on disk until import is confirmed.
    AwaitingConfirm,
    /// Game confirmed import and the staged bundle was deleted from device storage.
    Completed,
    /// Transfer or hand-off stopped with an error or pause.
    Failed,
}

impl TransferPhase {
    /// Stable lowercase token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Scanning => "scanning",
            Self::Connecting => "connecting",
            Self::Receiving => "receiving",
            Self::ReadyToForward => "ready_to_forward",
            Self::Forwarding => "forwarding",
            Self::AwaitingConfirm => "awaiting_confirm",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// Resume indicator displayed on the Receiving screen and reported by `companion.transfer`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeState {
    /// No partial file was present when this transfer started.
    #[default]
    Fresh,
    /// Continuing from committed chunks recorded in `.regia-part` / `.regia-bits`.
    ResumingPartial,
    /// Retrying after a mid-transfer disconnect while keeping committed chunks intact.
    Reconnecting,
    /// Transfer paused or dropped with partial data preserved on disk; ready to resume.
    Paused,
}

impl ResumeState {
    /// Stable lowercase token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::ResumingPartial => "resuming_partial",
            Self::Reconnecting => "reconnecting",
            Self::Paused => "paused",
        }
    }

    /// Plain US-English label for the Receiving screen.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fresh => "Fresh transfer",
            Self::ResumingPartial => "Resuming from partial file",
            Self::Reconnecting => "Reconnecting to sender",
            Self::Paused => "Paused (resume ready)",
        }
    }
}

/// Verified staged bundle waiting in the companion's private staging folder until import is
/// confirmed.
#[derive(Debug, Clone)]
pub struct StagedBundle {
    /// Plaintext verified file path inside `staging_dir`.
    pub bundle_path: PathBuf,
    /// Optional packed `.regiabundle` container path created for iOS share-sheet hand-off.
    pub container_path: Option<PathBuf>,
    /// Verified `regia-bundle/1` manifest.
    pub manifest: BundleManifest,
    /// Target package id resolved for the active OS.
    pub target_package: String,
}

/// Snapshot of local staging storage usage shown on the Settings screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSummary {
    /// Total bytes across all files in the staging directory (staged bundles + partials).
    pub staged_bytes: u64,
    /// Bytes held in `.regia-part` and `.regia-bits` partial resume files.
    pub partial_bytes: u64,
    /// Number of regular files in the staging directory.
    pub file_count: usize,
}

/// Live snapshot of the current transfer for UI rendering and `companion.transfer`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferSnapshot {
    /// Current lifecycle phase.
    pub phase: TransferPhase,
    /// True while a network receive or platform hand-off is actively running.
    pub active: bool,
    /// Current resume state.
    pub resume_state: ResumeState,
    /// Game id from pairing payload or verified manifest.
    pub game_id: Option<String>,
    /// Game display name once known from the manifest.
    pub game_display_name: Option<String>,
    /// Target package id for the active OS.
    pub package_id: Option<String>,
    /// Bundle file name once verified.
    pub bundle_name: Option<String>,
    /// Verified plaintext SHA-256 hex digest once verified.
    pub sha256: Option<String>,
    /// Committed plaintext bytes received so far.
    pub received_bytes: u64,
    /// Total plaintext bytes expected from the manifest.
    pub total_bytes: u64,
    /// Active or most recent peer LAN address.
    pub peer_address: Option<String>,
    /// Last error reason token or detail.
    pub error: Option<String>,
    /// Path of the staged file on disk while awaiting hand-off or confirmation.
    pub staged_path: Option<String>,
    /// True when the bundle was handed off and awaits explicit confirmation before deletion.
    pub awaiting_confirm: bool,
    /// True when a paused/dropped transfer can be resumed from partial files.
    pub can_resume: bool,
    /// Human-readable status summary shown on the Hand-off Result screen.
    pub result_detail: String,
}

/// Complete, headless-testable companion application controller.
pub struct CompanionCore {
    data_dir: PathBuf,
    staging_dir: PathBuf,
    catalog: GameCatalog,
    forwarder: Box<dyn BundleForwarder>,
    scanner: QrScanner,
    active_receive: Option<ReceiveHandle>,
    last_payload: Option<PairingPayload>,
    pending_bundle: Option<StagedBundle>,
    reconnect_window: Duration,
    screen: Screen,
    settings_section: SettingsSection,
    manual_entry_open: bool,
    manual_input: String,
    status_banner: Option<String>,
    transfer: TransferSnapshot,
}

impl CompanionCore {
    /// Creates a controller rooted at `data_dir` using `forwarder` for outbound game hand-off.
    ///
    /// Staging files live under `<data_dir>/handoff/` (matching the Android `FileProvider`
    /// `files-path` declaration) and are excluded from OS cloud backup where supported.
    pub fn new(data_dir: PathBuf, forwarder: Box<dyn BundleForwarder>) -> Result<Self, CompanionError> {
        fs::create_dir_all(&data_dir)?;
        let staging_dir = data_dir.join("handoff");
        fs::create_dir_all(&staging_dir)?;
        let _ = regia_handoff::platform::exclude_from_backup(&staging_dir);
        let catalog = GameCatalog::load(&data_dir)?;
        Ok(Self {
            data_dir,
            staging_dir,
            catalog,
            forwarder,
            scanner: QrScanner::new(),
            active_receive: None,
            last_payload: None,
            pending_bundle: None,
            reconnect_window: DEFAULT_RECONNECT_WINDOW,
            screen: Screen::Home,
            settings_section: SettingsSection::Overview,
            manual_entry_open: false,
            manual_input: String::new(),
            status_banner: None,
            transfer: TransferSnapshot::default(),
        })
    }

    /// Overrides the mid-transfer reconnect window (short windows keep headless tests crisp).
    pub fn set_reconnect_window(&mut self, window: Duration) {
        self.reconnect_window = window;
    }

    /// Root data directory (`games.json` lives here).
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Private staging directory where `.regia-part`, `.regia-bits`, verified files, and iOS
    /// `.regiabundle` containers live temporarily until confirmed and deleted.
    #[must_use]
    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    /// Current UI screen.
    #[must_use]
    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// Current Settings sub-view.
    #[must_use]
    pub fn settings_section(&self) -> SettingsSection {
        self.settings_section
    }

    /// Whether the manual pairing-code entry drawer is open on Home.
    #[must_use]
    pub fn manual_entry_open(&self) -> bool {
        self.manual_entry_open
    }

    /// Current manual pairing URI or 64-hex key text buffer.
    #[must_use]
    pub fn manual_input(&self) -> &str {
        &self.manual_input
    }

    /// Mutable access to the manual pairing input text buffer.
    pub fn manual_input_mut(&mut self) -> &mut String {
        &mut self.manual_input
    }

    /// Opens or closes the manual pairing entry box on Home.
    pub fn set_manual_entry_open(&mut self, open: bool) {
        self.manual_entry_open = open;
    }

    /// Optional status banner message shown on Home or Settings.
    #[must_use]
    pub fn status_banner(&self) -> Option<&str> {
        self.status_banner.as_deref()
    }

    /// Local catalog of Regia games discovered from verified manifests.
    #[must_use]
    pub fn games(&self) -> &[GameEntry] {
        self.catalog.games()
    }

    /// Updates a game's icon hash from raw icon bytes (SHA-256).
    pub fn set_game_icon_bytes(&mut self, game_id: &str, bytes: &[u8]) -> Result<String, CompanionError> {
        self.catalog.set_icon_bytes(game_id, bytes)
    }

    /// Snapshot of the current or most recent transfer.
    #[must_use]
    pub fn transfer(&self) -> &TransferSnapshot {
        &self.transfer
    }

    /// Currently staged verified bundle awaiting hand-off or import confirmation, if any.
    #[must_use]
    pub fn pending_bundle(&self) -> Option<&StagedBundle> {
        self.pending_bundle.as_ref()
    }

    /// Primary button label for the active platform's forwarder.
    #[must_use]
    pub fn forward_action_label(&self) -> &'static str {
        self.forwarder.action_label()
    }

    /// Navigates to a screen (and optionally toggles the About/Licences sub-view).
    pub fn navigate(&mut self, screen: Screen, about_licences: bool) {
        self.screen = screen;
        if screen == Screen::Settings {
            self.settings_section = if about_licences {
                SettingsSection::AboutLicences
            } else {
                SettingsSection::Overview
            };
        }
    }

    /// Launches the native platform QR scanner (`regia_handoff::platform`).
    pub fn start_qr_scan(&mut self) -> Result<(), CompanionError> {
        if self.active_receive.is_some() || self.transfer.phase == TransferPhase::Forwarding {
            return Err(CompanionError::Busy);
        }
        self.status_banner = None;
        self.scanner.start()?;
        if self.scanner.is_scanning() {
            self.transfer.phase = TransferPhase::Scanning;
            self.transfer.active = true;
            self.transfer.error = None;
        }
        Ok(())
    }

    /// Starts pulling a bundle from a `regia-companion:1?...` pairing URI using
    /// `regia_handoff::BundleReceiver`.
    ///
    /// When `stop_after_new_chunks` is `Some(n)`, stops cleanly after `n` newly committed chunks
    /// with reason `paused` so resume can be tested deterministically.
    pub fn start_receive_uri(
        &mut self,
        uri: &str,
        stop_after_new_chunks: Option<u32>,
    ) -> Result<(), CompanionError> {
        if self.active_receive.is_some() || self.transfer.phase == TransferPhase::Forwarding {
            return Err(CompanionError::Busy);
        }
        let payload = PairingPayload::parse(uri.trim())?;
        if payload.expired(SystemTime::now()) {
            return Err(CompanionError::Handoff(regia_handoff::HandoffError::Expired));
        }
        self.start_receive_payload(payload, stop_after_new_chunks)
    }

    /// Manual fallback: discovers a matching `_regia-handoff._tcp` server over mDNS/Bonjour and
    /// pulls the bundle using the typed 64-hex key.
    pub fn start_receive_typed_code(&mut self, key_hex: &str) -> Result<(), CompanionError> {
        if self.active_receive.is_some() || self.transfer.phase == TransferPhase::Forwarding {
            return Err(CompanionError::Busy);
        }
        let trimmed = key_hex.trim();
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CompanionError::BadParams(
                "typed pairing key must be 64 hex characters".to_owned(),
            ));
        }
        fs::create_dir_all(&self.staging_dir)?;
        let handle = BundleReceiver::start_typed(trimmed, &self.staging_dir)?;
        let resuming = has_partial_files(&self.staging_dir);
        self.active_receive = Some(handle);
        self.last_payload = None;
        self.manual_entry_open = false;
        self.status_banner = None;
        self.screen = Screen::Receiving;
        self.transfer = TransferSnapshot {
            phase: TransferPhase::Connecting,
            active: true,
            resume_state: if resuming {
                ResumeState::ResumingPartial
            } else {
                ResumeState::Fresh
            },
            game_id: None,
            game_display_name: None,
            package_id: None,
            bundle_name: None,
            sha256: None,
            received_bytes: 0,
            total_bytes: 0,
            peer_address: None,
            error: None,
            staged_path: None,
            awaiting_confirm: false,
            can_resume: false,
            result_detail: String::new(),
        };
        Ok(())
    }

    /// Submits whatever is currently typed in [`Self::manual_input`]: either a full
    /// `regia-companion:1?...` URI or a 64-hex key.
    pub fn submit_manual_input(&mut self) -> Result<(), CompanionError> {
        let text = self.manual_input.trim().to_owned();
        if text.is_empty() {
            return Err(CompanionError::BadParams(
                "enter a pairing URI or 64-hex pairing key".to_owned(),
            ));
        }
        if text.starts_with(regia_handoff::URI_PREFIX) {
            self.start_receive_uri(&text, None)
        } else {
            self.start_receive_typed_code(&text)
        }
    }

    /// Resumes a paused or dropped transfer using committed `.regia-part` and `.regia-bits` files.
    pub fn resume_transfer(&mut self) -> Result<(), CompanionError> {
        if self.active_receive.is_some() {
            return Err(CompanionError::Busy);
        }
        let Some(payload) = self.last_payload.clone() else {
            return Err(CompanionError::NoPausedTransfer);
        };
        if payload.expired(SystemTime::now()) {
            self.last_payload = None;
            self.transfer.can_resume = false;
            return Err(CompanionError::Handoff(regia_handoff::HandoffError::Expired));
        }
        self.start_receive_payload(payload, None)
    }

    fn start_receive_payload(
        &mut self,
        payload: PairingPayload,
        stop_after_new_chunks: Option<u32>,
    ) -> Result<(), CompanionError> {
        fs::create_dir_all(&self.staging_dir)?;
        let resuming = has_partial_files(&self.staging_dir) || self.transfer.received_bytes > 0;
        let handle = match stop_after_new_chunks {
            Some(cap) => BundleReceiver::start_request(
                payload.clone(),
                ReceiveRequest {
                    dest_dir: self.staging_dir.clone(),
                    stop_after_new_chunks: Some(cap),
                },
            )?,
            None => {
                BundleReceiver::start_resilient(payload.clone(), &self.staging_dir, self.reconnect_window)?
            }
        };
        let prev_received = if resuming { self.transfer.received_bytes } else { 0 };
        let prev_total = if resuming { self.transfer.total_bytes } else { 0 };
        let known_display = self
            .catalog
            .get(&payload.game_id)
            .map(|entry| entry.display_name.clone());
        self.active_receive = Some(handle);
        self.last_payload = Some(payload.clone());
        self.manual_entry_open = false;
        self.status_banner = None;
        self.screen = Screen::Receiving;
        self.transfer = TransferSnapshot {
            phase: TransferPhase::Connecting,
            active: true,
            resume_state: if resuming {
                ResumeState::ResumingPartial
            } else {
                ResumeState::Fresh
            },
            game_id: Some(payload.game_id),
            game_display_name: known_display,
            package_id: (!payload.package_id.is_empty()).then_some(payload.package_id),
            bundle_name: None,
            sha256: None,
            received_bytes: prev_received,
            total_bytes: prev_total,
            peer_address: None,
            error: None,
            staged_path: None,
            awaiting_confirm: false,
            can_resume: false,
            result_detail: String::new(),
        };
        Ok(())
    }

    /// Cancels an active receive or open scanner and returns to Home.
    pub fn cancel_transfer(&mut self) -> Result<(), CompanionError> {
        let mut did_cancel = false;
        if let Some(handle) = self.active_receive.take() {
            handle.cancel();
            did_cancel = true;
        }
        if self.scanner.is_scanning() {
            self.scanner.reset();
            did_cancel = true;
        }
        if !did_cancel && !self.transfer.can_resume {
            return Err(CompanionError::Handoff(regia_handoff::HandoffError::NotRunning));
        }
        self.last_payload = None;
        self.transfer.phase = TransferPhase::Idle;
        self.transfer.active = false;
        self.transfer.can_resume = false;
        self.transfer.error = None;
        self.status_banner = Some("Transfer cancelled.".to_owned());
        self.screen = Screen::Home;
        Ok(())
    }

    /// Polls platform launch URIs, the QR scanner, active LAN receive events, and async platform
    /// hand-off results. Call once per frame (or in a test loop).
    pub fn poll(&mut self) {
        let _span = tracing::debug_span!(target: "companion_app", "companion.poll").entered();

        if self.active_receive.is_none()
            && self.transfer.phase == TransferPhase::Idle
            && let Some(uri) = platform::take_launch_pairing_uri()
            && let Err(err) = self.start_receive_uri(&uri, None)
        {
            self.status_banner = Some(format!("Pairing link rejected: {err}"));
        }

        if let Some(ev) = self.scanner.poll() {
            self.handle_scanner_event(ev);
        }

        let drained = self
            .active_receive
            .as_ref()
            .map(ReceiveHandle::poll)
            .unwrap_or_default();
        for event in drained {
            self.handle_receive_event(event);
        }

        if self.transfer.phase == TransferPhase::Forwarding
            && let Some(outcome) = self.forwarder.poll()
        {
            self.apply_forward_outcome(outcome);
        }
    }

    fn handle_scanner_event(&mut self, event: ScannerPollEvent) {
        match event {
            ScannerPollEvent::Scanned(uri) => {
                self.transfer.active = false;
                if let Err(err) = self.start_receive_uri(&uri, None) {
                    self.transfer.phase = TransferPhase::Failed;
                    self.transfer.error = Some(err.reason_code().to_owned());
                    self.transfer.result_detail = err.to_string();
                    self.screen = Screen::HandoffResult;
                }
            }
            ScannerPollEvent::FallbackManual { reason } => {
                self.transfer.phase = TransferPhase::Idle;
                self.transfer.active = false;
                self.manual_entry_open = true;
                self.status_banner = Some(reason);
                self.screen = Screen::Home;
            }
            ScannerPollEvent::Cancelled => {
                self.transfer.phase = TransferPhase::Idle;
                self.transfer.active = false;
                self.status_banner = Some("Scan cancelled.".to_owned());
                self.screen = Screen::Home;
            }
            ScannerPollEvent::Failed { reason } => {
                self.transfer.phase = TransferPhase::Failed;
                self.transfer.active = false;
                self.transfer.error = Some(reason.clone());
                self.transfer.result_detail = format!("QR scan failed: {reason}");
                self.screen = Screen::HandoffResult;
            }
        }
    }

    fn handle_receive_event(&mut self, event: ReceiveEvent) {
        match event {
            ReceiveEvent::Connecting { address } => {
                if self.transfer.received_bytes > 0 {
                    self.transfer.resume_state = ResumeState::Reconnecting;
                }
                self.transfer.phase = TransferPhase::Connecting;
                self.transfer.peer_address = Some(address);
            }
            ReceiveEvent::Progress { received, total } => {
                self.transfer.phase = TransferPhase::Receiving;
                if self.transfer.resume_state == ResumeState::Reconnecting {
                    self.transfer.resume_state = ResumeState::ResumingPartial;
                }
                self.transfer.received_bytes = received;
                self.transfer.total_bytes = total;
            }
            ReceiveEvent::Verified { path, manifest } => {
                self.active_receive = None;
                let fallback_pkg = self.last_payload.take().map(|p| p.package_id).unwrap_or_default();
                let target_package = resolve_target_package(&manifest.packages, &fallback_pkg);
                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                if let Err(err) = self.catalog.record_manifest(&manifest, &fallback_pkg, now_unix) {
                    tracing::warn!(target: "companion_app", "failed to save games catalog: {err}");
                }
                self.transfer = TransferSnapshot {
                    phase: TransferPhase::ReadyToForward,
                    active: false,
                    resume_state: self.transfer.resume_state,
                    game_id: Some(manifest.game_id.clone()),
                    game_display_name: Some(manifest.game_display_name.clone()),
                    package_id: (!target_package.is_empty()).then_some(target_package.clone()),
                    bundle_name: Some(manifest.name.clone()),
                    sha256: Some(manifest.sha256.clone()),
                    received_bytes: manifest.size,
                    total_bytes: manifest.size,
                    peer_address: self.transfer.peer_address.clone(),
                    error: None,
                    staged_path: Some(path.display().to_string()),
                    awaiting_confirm: false,
                    can_resume: false,
                    result_detail: format!(
                        "Verified {} ({}). Ready to hand off to {}.",
                        manifest.name,
                        format_bytes(manifest.size),
                        manifest.game_display_name
                    ),
                };
                self.pending_bundle = Some(StagedBundle {
                    bundle_path: path,
                    container_path: None,
                    manifest: *manifest,
                    target_package,
                });
                self.screen = Screen::HandoffResult;
            }
            ReceiveEvent::Failed { reason } => {
                self.active_receive = None;
                self.transfer.active = false;
                if reason == "cancelled" {
                    self.last_payload = None;
                    self.transfer.phase = TransferPhase::Idle;
                    self.transfer.can_resume = false;
                    self.transfer.error = None;
                    self.screen = Screen::Home;
                    return;
                }
                let resumable = (reason == "paused" || reason == "no_address")
                    && self.last_payload.is_some()
                    && has_partial_files(&self.staging_dir);
                if resumable {
                    self.transfer.resume_state = ResumeState::Paused;
                    self.transfer.phase = TransferPhase::Failed;
                    self.transfer.error = Some(reason.clone());
                    self.transfer.can_resume = true;
                    self.transfer.result_detail =
                        "Connection interrupted. Committed chunks are saved; tap Resume to continue."
                            .to_owned();
                    self.screen = Screen::Receiving;
                } else {
                    self.last_payload = None;
                    self.transfer.phase = TransferPhase::Failed;
                    self.transfer.error = Some(reason.clone());
                    self.transfer.can_resume = false;
                    self.transfer.result_detail = format!("Transfer failed ({reason}).");
                    self.screen = Screen::HandoffResult;
                }
            }
        }
    }

    /// Hands the currently verified staged bundle to the target game via the platform forwarder.
    ///
    /// On Android this launches an explicit `IMPORT_BUNDLE` intent with a `FileProvider` content
    /// URI, `EXTRA_MANIFEST`, and `FLAG_GRANT_READ_URI_PERMISSION`. On iOS this packs a
    /// `.regiabundle` container (`org.regiaengine.bundle`) and opens the share sheet.
    pub fn forward_pending(&mut self) -> Result<ForwardOutcome, CompanionError> {
        let Some(staged) = self.pending_bundle.as_ref() else {
            return Err(CompanionError::NoPendingBundle);
        };
        let req = ForwardRequest {
            bundle_path: staged.bundle_path.clone(),
            staging_dir: self.staging_dir.clone(),
            manifest: staged.manifest.clone(),
            target_package: staged.target_package.clone(),
        };
        let outcome = self.forwarder.start(&req)?;
        self.apply_forward_outcome(outcome.clone());
        Ok(outcome)
    }

    fn apply_forward_outcome(&mut self, outcome: ForwardOutcome) {
        match outcome {
            ForwardOutcome::InFlight { container_path } => {
                if let Some(staged) = self.pending_bundle.as_mut()
                    && container_path.is_some()
                {
                    staged.container_path = container_path;
                }
                self.transfer.phase = TransferPhase::Forwarding;
                self.transfer.active = true;
                self.transfer.error = None;
                self.transfer.result_detail = "Handing verified bundle to target game...".to_owned();
                self.screen = Screen::HandoffResult;
            }
            ForwardOutcome::Confirmed { detail } => {
                self.delete_pending_files();
                self.transfer.phase = TransferPhase::Completed;
                self.transfer.active = false;
                self.transfer.awaiting_confirm = false;
                self.transfer.staged_path = None;
                self.transfer.error = None;
                self.transfer.result_detail = format!("{detail} Staged copy deleted.");
                self.screen = Screen::HandoffResult;
            }
            ForwardOutcome::AwaitingConfirmation {
                detail,
                container_path,
            } => {
                if let Some(staged) = self.pending_bundle.as_mut()
                    && container_path.is_some()
                {
                    staged.container_path = container_path;
                }
                self.transfer.phase = TransferPhase::AwaitingConfirm;
                self.transfer.active = false;
                self.transfer.awaiting_confirm = true;
                self.transfer.error = None;
                self.transfer.result_detail = detail;
                self.screen = Screen::HandoffResult;
            }
            ForwardOutcome::Cancelled => {
                self.transfer.phase = TransferPhase::ReadyToForward;
                self.transfer.active = false;
                self.transfer.awaiting_confirm = false;
                self.transfer.error = None;
                self.transfer.result_detail =
                    "Hand-off cancelled. Verified bundle is kept until imported.".to_owned();
                self.screen = Screen::HandoffResult;
            }
            ForwardOutcome::Failed { reason } => {
                self.transfer.phase = TransferPhase::Failed;
                self.transfer.active = false;
                self.transfer.awaiting_confirm = false;
                self.transfer.error = Some(reason.clone());
                self.transfer.result_detail = format!("Hand-off failed ({reason}). Bundle kept for retry.");
                self.screen = Screen::HandoffResult;
            }
        }
    }

    /// Confirms that the target game imported the staged bundle and deletes the local staged
    /// copy (and any `.regiabundle` container) from device storage.
    pub fn confirm_import(&mut self) -> Result<u64, CompanionError> {
        if self.pending_bundle.is_none() {
            return Err(CompanionError::NoPendingBundle);
        }
        let freed = self.delete_pending_files();
        self.forwarder.reset();
        self.transfer.phase = TransferPhase::Completed;
        self.transfer.active = false;
        self.transfer.awaiting_confirm = false;
        self.transfer.staged_path = None;
        self.transfer.error = None;
        self.transfer.result_detail = format!(
            "Import confirmed. Deleted staged copy ({} freed).",
            format_bytes(freed)
        );
        self.screen = Screen::HandoffResult;
        Ok(freed)
    }

    fn delete_pending_files(&mut self) -> u64 {
        let mut freed = 0u64;
        if let Some(staged) = self.pending_bundle.take() {
            freed = freed.saturating_add(remove_file_counting(&staged.bundle_path));
            if let Some(container) = staged.container_path {
                freed = freed.saturating_add(remove_file_counting(&container));
            }
        }
        freed
    }

    /// Measures storage currently used by staged bundles and partial resume files.
    #[must_use]
    pub fn storage_summary(&self) -> StorageSummary {
        let Ok(entries) = fs::read_dir(&self.staging_dir) else {
            return StorageSummary::default();
        };
        let mut summary = StorageSummary::default();
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let len = meta.len();
            summary.staged_bytes = summary.staged_bytes.saturating_add(len);
            summary.file_count = summary.file_count.saturating_add(1);
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".regia-part") || name.ends_with(".regia-bits") {
                summary.partial_bytes = summary.partial_bytes.saturating_add(len);
            }
        }
        summary
    }

    /// Removes all cached partial files and unconfirmed staged bundles from the staging folder.
    /// Refuses while a transfer is actively downloading. Preserves the local game list (`games.json`).
    pub fn clear_cache(&mut self) -> Result<u64, CompanionError> {
        if self.active_receive.is_some() || self.transfer.phase == TransferPhase::Forwarding {
            return Err(CompanionError::TransferActive);
        }
        let mut freed = 0u64;
        if let Ok(entries) = fs::read_dir(&self.staging_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    freed = freed.saturating_add(remove_file_counting(&path));
                }
            }
        }
        self.pending_bundle = None;
        self.last_payload = None;
        self.forwarder.reset();
        self.transfer = TransferSnapshot::default();
        self.status_banner = Some(format!("Cleared cache ({} freed).", format_bytes(freed)));
        Ok(freed)
    }
}

fn remove_file_counting(path: &Path) -> u64 {
    let len = fs::metadata(path).map_or(0, |m| m.len());
    match fs::remove_file(path) {
        Ok(()) => len,
        Err(_) => 0,
    }
}

fn has_partial_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        name.ends_with(".regia-part") || name.ends_with(".regia-bits")
    })
}

/// Formats byte sizes in human-readable US-English units.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
