// SPDX-License-Identifier: MPL-2.0
//! Platform glue for companion handoff (QR scanner, inbox path, backup exclusion, background
//! lifecycle, inbound `.regiabundle` import, and Android `IMPORT_BUNDLE`; ADR-16558, ADR-16560).
//!
//! OS-specific calls live in `platform/<os>.rs` behind `cfg(target_os = ...)`. The state machines
//! and path/record helpers live here so Linux host tests cover them directly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::container::{REGIABUNDLE_EXTENSION, import_regiabundle};
use crate::error::{HandoffError, lock};
use crate::payload::PairingPayload;
use crate::receiver::ReceiveEvent;

#[cfg(target_os = "ios")]
pub mod ios;

/// Camera permission state reported by the host OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraPermission {
    /// The user has not been prompted yet.
    NotDetermined,
    /// Camera access is granted.
    Authorized,
    /// The user explicitly denied camera access.
    Denied,
    /// Parental controls or device policy restrict camera access.
    Restricted,
    /// This platform or device has no camera scanner backend.
    Unavailable,
}

impl CameraPermission {
    /// Stable lowercase token for agent status reporting.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotDetermined => "not_determined",
            Self::Authorized => "authorized",
            Self::Denied => "denied",
            Self::Restricted => "restricted",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Whether the native QR camera scanner can run on this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannerAvailability {
    /// Hardware and OS support a live camera QR scanner.
    pub supported: bool,
    /// The scanner can be presented now (hardware present and camera access not denied/restricted).
    pub available: bool,
    /// Current camera authorization state.
    pub camera_permission: CameraPermission,
    /// Why the typed-code + mDNS fallback should be offered instead of the camera, when `available`
    /// is `false`.
    pub fallback_reason: Option<String>,
}

impl ScannerAvailability {
    /// `true` when the UI should fall back to the typed 64-hex code + mDNS discovery flow.
    #[must_use]
    pub fn should_use_typed_fallback(&self) -> bool {
        !self.supported || !self.available
    }
}

/// Result delivered when the native QR scanner finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// A QR code payload string was decoded (typically `regia-companion:1?...`).
    ScannedUri(String),
    /// Camera scanning is unavailable or denied; fall back to typed-code entry over mDNS.
    FallbackTypedCode,
    /// The user dismissed the scanner without scanning a code.
    Cancelled,
    /// The scanner could not start for a runtime reason.
    Unavailable {
        /// Human-readable reason.
        reason: String,
    },
}

/// Resolved app-private inbox directory and whether OS cloud backup excludes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxInfo {
    /// Directory where verified bundles are stored.
    pub path: PathBuf,
    /// `true` when the directory is excluded from cloud backup (e.g., iOS
    /// `NSURLIsExcludedFromBackupKey`).
    pub excluded_from_backup: bool,
}

/// Platform status snapshot reported by `handoff.status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformStatus {
    /// Camera QR scanner availability and permission state.
    pub scanner: ScannerAvailability,
    /// App-private inbox location when the platform defines a default inbox.
    pub inbox: Option<InboxInfo>,
}

/// Callback invoked when an inbound `.regiabundle` file finishes verification or fails.
pub type InboundCallback = Arc<dyn Fn(ReceiveEvent) + Send + Sync>;

struct InboundConfig {
    expected_game_id: String,
    inbox_dir: PathBuf,
    on_event: Option<InboundCallback>,
}

static INBOUND_CONFIG: OnceLock<Mutex<Option<InboundConfig>>> = OnceLock::new();
static INBOUND_EVENTS: OnceLock<Mutex<Vec<ReceiveEvent>>> = OnceLock::new();
static INBOUND_URIS: OnceLock<Mutex<Vec<PairingPayload>>> = OnceLock::new();

fn inbound_config() -> &'static Mutex<Option<InboundConfig>> {
    INBOUND_CONFIG.get_or_init(|| Mutex::new(None))
}

fn inbound_events() -> &'static Mutex<Vec<ReceiveEvent>> {
    INBOUND_EVENTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn inbound_uris() -> &'static Mutex<Vec<PairingPayload>> {
    INBOUND_URIS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Pure helper computing the iOS inbox path (`<Documents>/inbox`).
#[must_use]
pub fn ios_inbox_dir(documents_dir: &Path) -> PathBuf {
    documents_dir.join("inbox")
}

/// Pure helper evaluating scanner availability from hardware support and camera permission.
#[must_use]
pub fn evaluate_scanner_availability(
    has_camera_hardware: bool,
    permission: CameraPermission,
) -> ScannerAvailability {
    if !has_camera_hardware {
        return ScannerAvailability {
            supported: false,
            available: false,
            camera_permission: permission,
            fallback_reason: Some("no_camera_hardware".to_string()),
        };
    }
    match permission {
        CameraPermission::Authorized | CameraPermission::NotDetermined => ScannerAvailability {
            supported: true,
            available: true,
            camera_permission: permission,
            fallback_reason: None,
        },
        CameraPermission::Denied => ScannerAvailability {
            supported: true,
            available: false,
            camera_permission: permission,
            fallback_reason: Some("camera_permission_denied".to_string()),
        },
        CameraPermission::Restricted => ScannerAvailability {
            supported: true,
            available: false,
            camera_permission: permission,
            fallback_reason: Some("camera_permission_restricted".to_string()),
        },
        CameraPermission::Unavailable => ScannerAvailability {
            supported: false,
            available: false,
            camera_permission: permission,
            fallback_reason: Some("camera_unavailable".to_string()),
        },
    }
}

/// Parse an RFC 6763 DNS-SD TXT record (length-prefixed `key=value` entries).
#[must_use]
pub fn parse_dns_txt_record(bytes: &[u8]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let len = usize::from(bytes[at]);
        at += 1;
        if len == 0 {
            continue;
        }
        let Some(entry) = bytes.get(at..at.saturating_add(len)) else {
            break;
        };
        at += len;
        if let Ok(text) = std::str::from_utf8(entry)
            && let Some((key, value)) = text.split_once('=')
            && !key.is_empty()
        {
            map.insert(key.to_string(), value.to_string());
        }
    }
    map
}

/// Query native QR scanner availability and camera permission on the current platform.
#[must_use]
pub fn scanner_availability() -> ScannerAvailability {
    #[cfg(target_os = "ios")]
    {
        ios::scanner_availability()
    }
    #[cfg(not(target_os = "ios"))]
    {
        ScannerAvailability {
            supported: false,
            available: false,
            camera_permission: CameraPermission::Unavailable,
            fallback_reason: Some("platform_unsupported".to_string()),
        }
    }
}

/// Resolve and prepare the platform's default app-private inbox directory.
///
/// On iOS this creates `<Container>/Documents/inbox/` and sets `NSURLIsExcludedFromBackupKey` so
/// multi-gigabyte bundles are not uploaded to iCloud Backup. Returns `Ok(None)` on desktop
/// platforms where the caller supplies `dest_dir` explicitly.
pub fn default_inbox_dir() -> Result<Option<InboxInfo>, HandoffError> {
    #[cfg(target_os = "ios")]
    {
        ios::default_inbox_dir().map(Some)
    }
    #[cfg(not(target_os = "ios"))]
    {
        Ok(None)
    }
}

/// Mark `path` excluded from cloud backup when supported by the OS.
///
/// On iOS this sets `NSURLIsExcludedFromBackupKey = true` and returns `Ok(true)`. On platforms
/// without an equivalent per-path backup attribute this is a no-op returning `Ok(false)`.
pub fn exclude_from_backup(path: &Path) -> Result<bool, HandoffError> {
    #[cfg(target_os = "ios")]
    {
        ios::exclude_from_backup(path)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Snapshot scanner availability, camera permission, and default inbox status for `handoff.status`.
#[must_use]
pub fn platform_status() -> PlatformStatus {
    let scanner = scanner_availability();
    let inbox = default_inbox_dir().ok().flatten();
    PlatformStatus { scanner, inbox }
}

/// Present the native camera QR scanner when supported and available.
///
/// When the camera is unavailable, denied, or running on the iOS Simulator, invokes `on_result`
/// with [`ScanOutcome::FallbackTypedCode`] immediately so the caller can show typed-code entry.
pub fn present_qr_scanner<F>(on_result: F) -> Result<(), HandoffError>
where
    F: FnOnce(ScanOutcome) + Send + 'static,
{
    #[cfg(target_os = "ios")]
    {
        ios::present_qr_scanner(Box::new(on_result))
    }
    #[cfg(not(target_os = "ios"))]
    {
        on_result(ScanOutcome::FallbackTypedCode);
        Ok(())
    }
}

/// Configure inbound `.regiabundle` file handling (open-URL / share-sheet / `simctl openurl`).
///
/// On iOS this installs `application:openURL:options:` on the active `UIApplicationDelegate` and
/// `scene:openURLContexts:` on any connected `UISceneDelegate`, and drains any `.regiabundle`
/// files that UIKit already placed in `<Container>/Documents/Inbox/` before the app initialized.
pub fn install_open_url_handler(
    expected_game_id: String,
    inbox_dir: PathBuf,
    on_event: Option<InboundCallback>,
) -> Result<(), HandoffError> {
    if expected_game_id.is_empty() {
        return Err(HandoffError::BadManifest("expected_game_id".to_string()));
    }
    std::fs::create_dir_all(&inbox_dir)?;
    let _ = exclude_from_backup(&inbox_dir);
    *lock(inbound_config()) = Some(InboundConfig {
        expected_game_id,
        inbox_dir,
        on_event,
    });
    #[cfg(target_os = "ios")]
    {
        ios::install_open_url_hooks();
        ios::drain_system_inbox();
    }
    Ok(())
}

/// Import an incoming `.regiabundle` file using the currently installed inbound handler, pushing
/// [`ReceiveEvent::Verified`] or [`ReceiveEvent::Failed`] to the inbound queue and callback.
pub fn handle_inbound_file(source: &Path) -> ReceiveEvent {
    let snapshot = {
        let guard = lock(inbound_config());
        guard.as_ref().map(|cfg| {
            (
                cfg.expected_game_id.clone(),
                cfg.inbox_dir.clone(),
                cfg.on_event.clone(),
            )
        })
    };
    let Some((expected_game_id, inbox_dir, on_event)) = snapshot else {
        let ev = ReceiveEvent::Failed {
            reason: "protocol".to_string(),
        };
        push_inbound_event(ev.clone(), None);
        return ev;
    };
    let ev = match import_regiabundle(source, &expected_game_id, &inbox_dir) {
        Ok((path, manifest)) => ReceiveEvent::Verified {
            path,
            manifest: Box::new(manifest),
        },
        Err(err) => ReceiveEvent::Failed {
            reason: import_reason_token(&err).to_string(),
        },
    };
    push_inbound_event(ev.clone(), on_event);
    ev
}

/// Record a pairing URI delivered via open-URL / Universal Link (`regia-companion:1?...`).
pub fn handle_inbound_pairing_uri(uri: &str) -> Result<PairingPayload, HandoffError> {
    let payload = PairingPayload::parse(uri)?;
    lock(inbound_uris()).push(payload.clone());
    Ok(payload)
}

/// Drain every inbound `.regiabundle` import event queued since the previous call.
#[must_use]
pub fn poll_inbound_events() -> Vec<ReceiveEvent> {
    std::mem::take(&mut *lock(inbound_events()))
}

/// Drain every pairing URI received via open-URL since the previous call.
#[must_use]
pub fn poll_inbound_pairing_uris() -> Vec<PairingPayload> {
    std::mem::take(&mut *lock(inbound_uris()))
}

/// Scan `staging_dir` (such as iOS's `<Container>/Documents/Inbox/`) for `*.regiabundle` files,
/// import each through [`handle_inbound_file`], and remove the staging copy afterward.
pub fn drain_staging_inbox(staging_dir: &Path) -> Vec<ReceiveEvent> {
    let Ok(entries) = std::fs::read_dir(staging_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(REGIABUNDLE_EXTENSION))
        })
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let ev = handle_inbound_file(&path);
        let _ = std::fs::remove_file(&path);
        out.push(ev);
    }
    out
}

fn push_inbound_event(event: ReceiveEvent, callback: Option<InboundCallback>) {
    lock(inbound_events()).push(event.clone());
    if let Some(cb) = callback {
        cb(event);
    }
}

fn import_reason_token(err: &HandoffError) -> &'static str {
    match err {
        HandoffError::HashMismatch => "hash_mismatch",
        HandoffError::Io(_) => "io",
        HandoffError::BadManifest(_) => "bad_manifest",
        _ => "protocol",
    }
}

// ---------------------------------------------------------------------------------------------
// Background lifecycle coordination (UIApplication background task on iOS; host-testable state)
// ---------------------------------------------------------------------------------------------

/// Process-wide coordinator shared between OS background/foreground notifications and active
/// receivers.
///
/// When the app enters the background on iOS, a `UIApplication` background task keeps the process
/// alive long enough to finish the chunk currently in flight and sync its bitmap bit, then the
/// receiver ends the background task and pauses on a condvar until foregrounding (or cancel).
pub struct BackgroundCoordinator {
    state: Mutex<BgState>,
    wake: Condvar,
    paused_count: AtomicU64,
}

#[derive(Default)]
struct BgState {
    in_background: bool,
    active_receivers: u32,
}

static BACKGROUND_COORDINATOR: OnceLock<BackgroundCoordinator> = OnceLock::new();

/// Access the process-wide background lifecycle coordinator.
#[must_use]
pub fn background_coordinator() -> &'static BackgroundCoordinator {
    let coord = BACKGROUND_COORDINATOR.get_or_init(BackgroundCoordinator::new);
    #[cfg(target_os = "ios")]
    ios::install_lifecycle_observers();
    coord
}

impl BackgroundCoordinator {
    /// Construct a fresh coordinator (exposed for isolated unit tests).
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(BgState::default()),
            wake: Condvar::new(),
            paused_count: AtomicU64::new(0),
        }
    }

    /// Record that a receiver loop has started.
    pub(crate) fn register_receiver(&self) {
        let mut guard = lock(&self.state);
        guard.active_receivers = guard.active_receivers.saturating_add(1);
    }

    /// Record that a receiver loop has exited.
    pub(crate) fn unregister_receiver(&self) {
        let mut guard = lock(&self.state);
        guard.active_receivers = guard.active_receivers.saturating_sub(1);
        if guard.active_receivers == 0 {
            #[cfg(target_os = "ios")]
            ios::end_background_task();
        }
    }

    /// Notify that the application entered the background.
    ///
    /// On iOS, when a receive is active, this starts a `UIApplication` background task so the
    /// in-flight chunk can finish and commit before pausing.
    pub fn notify_background(&self) {
        let has_active = {
            let mut guard = lock(&self.state);
            guard.in_background = true;
            guard.active_receivers > 0
        };
        if has_active {
            #[cfg(target_os = "ios")]
            ios::begin_background_task();
        }
    }

    /// Notify that the application returned to the foreground; wakes any paused receivers so they
    /// resume from the next unverified chunk.
    pub fn notify_foreground(&self) {
        {
            let mut guard = lock(&self.state);
            guard.in_background = false;
        }
        #[cfg(target_os = "ios")]
        ios::end_background_task();
        self.wake.notify_all();
    }

    /// Wake parked receivers (called when a receiver is cancelled).
    pub fn wake_all(&self) {
        self.wake.notify_all();
    }

    /// Whether the app is currently backgrounded.
    #[must_use]
    pub fn is_background(&self) -> bool {
        lock(&self.state).in_background
    }

    /// Number of times a receiver paused at a chunk boundary while backgrounded.
    #[must_use]
    pub fn paused_count(&self) -> u64 {
        self.paused_count.load(Ordering::Acquire)
    }

    /// If backgrounded, release the iOS background task (the current chunk is already committed)
    /// and wait until foregrounding or `cancel` becomes `true`.
    ///
    /// Returns `true` if cancelled while waiting, `false` if resumed in the foreground.
    pub(crate) fn pause_if_background(&self, cancel: &AtomicBool) -> bool {
        let mut guard = lock(&self.state);
        if !guard.in_background {
            return cancel.load(Ordering::Acquire);
        }
        self.paused_count.fetch_add(1, Ordering::AcqRel);
        #[cfg(target_os = "ios")]
        ios::end_background_task();
        while guard.in_background && !cancel.load(Ordering::Acquire) {
            guard = self
                .wake
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        cancel.load(Ordering::Acquire)
    }
}

impl Default for BackgroundCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

/// Optional OS-native Bonjour browse used on iOS (avoids raw multicast sockets, which require
/// Apple's managed multicast entitlement on physical devices).
#[cfg(target_os = "ios")]
pub(crate) fn browse_bonjour_match(
    game_id: Option<&str>,
    manifest_path: Option<&str>,
) -> Option<crate::mdns::Announced> {
    ios::browse_bonjour(game_id, manifest_path)
}

#[cfg(target_os = "android")]
mod android;
#[cfg(not(target_os = "android"))]
mod other;

#[cfg(target_os = "android")]
use android as imp;
#[cfg(not(target_os = "android"))]
use other as imp;

/// Status of the platform QR code scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScannerStatus {
    /// Ready to launch a scan.
    Idle,
    /// Platform scanner UI is open.
    Scanning,
    /// A QR payload was captured and is ready to read.
    Scanned,
    /// The player cancelled the scan.
    Cancelled,
    /// The scanner reported an error.
    Failed,
    /// This platform has no integrated camera scanner (desktop uses manual/agent URI entry).
    Unavailable,
}

impl ScannerStatus {
    /// Stable lowercase token for agent status payloads and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Scanning => "scanning",
            Self::Scanned => "scanned",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Snapshot of the platform scanner reported by `handoff.status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannerSnapshot {
    /// Current scanner state.
    pub state: ScannerStatus,
    /// Last error message when [`Self::state`] is [`ScannerStatus::Failed`], otherwise `None`.
    pub error: Option<String>,
}

/// One queued inbound `org.regiaengine.companion.IMPORT_BUNDLE` intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingImport {
    /// `content://` URI from the intent's data or clip data.
    pub uri: String,
    /// Raw `regia-bundle/1` manifest JSON from the intent extra, or `None` when omitted.
    pub manifest_json: Option<String>,
}

/// One verified bundle file stored in an inbox directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxEntry {
    /// Single file name inside the inbox.
    pub name: String,
    /// File length in bytes.
    pub size: u64,
}

/// Default app-private inbox directory (`files/inbox/` on Android; `None` on desktop).
#[must_use]
pub fn app_inbox_dir() -> Option<PathBuf> {
    imp::app_inbox_dir()
}

/// Resolves [`app_inbox_dir`] and creates the directory when missing.
pub fn ensure_app_inbox_dir() -> Result<PathBuf, HandoffError> {
    let dir = app_inbox_dir().ok_or_else(|| {
        HandoffError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "app inbox directory is unavailable",
        ))
    })?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Launches the platform QR scanner (Google Code Scanner on Android; unsupported on desktop).
pub fn start_qr_scan() -> Result<(), HandoffError> {
    imp::start_qr_scan()
}

/// Polls the current scanner state and optional error message.
#[must_use]
pub fn poll_qr_scan() -> ScannerSnapshot {
    imp::poll_qr_scan()
}

/// Consumes a completed scanned QR payload string, resetting the scanner to idle.
#[must_use]
pub fn take_qr_scan_result() -> Option<String> {
    imp::take_qr_scan_result()
}

/// Resets a terminal scanner state back to idle.
pub fn reset_qr_scan() {
    imp::reset_qr_scan();
}

/// Dequeues the next inbound `IMPORT_BUNDLE` intent delivered to the app.
#[must_use]
pub fn take_pending_import() -> Option<PendingImport> {
    imp::take_pending_import()
}

/// Opens a granted platform content URI read-only as a [`std::fs::File`].
pub fn open_import_stream(uri: &str) -> Result<std::fs::File, HandoffError> {
    imp::open_import_stream(uri)
}

/// Lists verified bundle files in `dir`, sorted by name. Partial transfers (`.regia-part`), chunk
/// bitmaps (`.regia-bits`), and atomic staging files (`.tmp`) are omitted.
#[must_use]
pub fn list_inbox(dir: &Path) -> Vec<InboxEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".regia-part") || name.ends_with(".regia-bits") || name.ends_with(".tmp") {
            continue;
        }
        out.push(InboxEntry {
            name,
            size: meta.len(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}
