// SPDX-License-Identifier: MPL-2.0
//! The `web.*` status answers (spec 141 § 10). The browser game host fills them from the state it
//! actually selected and observed; this crate only carries and serializes them. None of these
//! types has a field for a token, a URL query, a credential or a save's contents, so a status can
//! never leak one (the `web_agent_reports_real_capabilities` test also scans the serialized text).

use serde::{Deserialize, Serialize};

/// Which status a `web.*` method answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusKind {
    /// `web.capabilities`.
    Capabilities,
    /// `web.package_status`.
    Package,
    /// `web.storage_status`.
    Storage,
    /// `web.lifecycle_status`.
    Lifecycle,
    /// `web.network_status`.
    Network,
}

/// The graphics backend the game selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsBackend {
    /// WebGPU.
    Webgpu,
    /// WebGL2 (the forced or automatic fallback).
    Webgl2,
}

/// A render pass the selected tier turned off, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisabledPass {
    /// Pass name (as in the native render profile).
    pub pass: String,
    /// Why: a lowercase reason code (`backend_lacks_compute`, `tier_low`, `forced_off`, ...).
    pub reason: String,
}

/// How the game schedules work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WorkerMode {
    /// Everything on the page's main thread (no cross-origin isolation, or workers refused).
    SingleThread,
    /// A pool of Rust worker jobs over shared memory.
    WorkerPool {
        /// Workers running.
        workers: u32,
    },
}

/// The audio context's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioState {
    /// Waiting for a real user activation (`web_audio_locked`).
    Locked,
    /// Producing output.
    Running,
    /// Suspended by the game (page hidden, game paused).
    Suspended,
    /// No WebAudio in this browser.
    Unavailable,
}

/// Input locks and devices the page holds now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputLocks {
    /// Pointer lock is held.
    pub pointer_lock: bool,
    /// Keyboard lock is held.
    pub keyboard_lock: bool,
    /// Connected gamepads seen by the page.
    pub gamepads: u32,
}

/// Where saves go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageBackend {
    /// Origin private file system.
    Opfs,
    /// IndexedDB.
    IndexedDb,
    /// Nothing persistent (private mode or storage refused); saves last for the session only.
    MemoryOnly,
}

/// A browser network transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    /// HTTP/3 WebTransport.
    WebTransport,
    /// Secure WebSocket.
    WebSocket,
}

/// A feature this page does not have, with the code a call for it answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnavailableFeature {
    /// Feature name (`threads`, `webgpu`, `web_transport`, `lockstep`, ...).
    pub feature: String,
    /// The `web_*` code a call for it answers.
    pub code: String,
}

/// `web.capabilities`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebCapabilities {
    /// Selected backend.
    pub backend: GraphicsBackend,
    /// Selected quality tier (`low`, `standard`, `high`).
    pub tier: String,
    /// Passes the tier or backend turned off.
    pub disabled_passes: Vec<DisabledPass>,
    /// `crossOriginIsolated` as the page sees it.
    pub cross_origin_isolated: bool,
    /// Shared memory (`SharedArrayBuffer` over a shared wasm memory) is in use.
    pub shared_memory: bool,
    /// The scheduling the game chose.
    pub workers: WorkerMode,
    /// Audio state.
    pub audio: AudioState,
    /// Input locks.
    pub input: InputLocks,
    /// Save backend.
    pub storage: StorageBackend,
    /// Transports this page can open, in preference order.
    pub transports: Vec<TransportKind>,
    /// Features this page lacks.
    pub unavailable: Vec<UnavailableFeature>,
    /// Always `true` when this answer arrives: the development bridge is in this package.
    pub dev_bridge: bool,
}

/// The package cache state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    /// Fetched from the network this load.
    Cold,
    /// Served from the browser cache, verified.
    Warm,
    /// A cached copy failed verification and was refetched.
    Refetched,
    /// Caching is off for this package.
    Disabled,
}

/// `web.package_status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageStatus {
    /// Package id.
    pub package: String,
    /// Game version.
    pub version: String,
    /// Content hash of the package manifest (hex).
    pub content_hash: String,
    /// Files the manifest lists.
    pub files_total: u32,
    /// Files fetched and verified so far.
    pub files_verified: u32,
    /// Bytes the manifest lists.
    pub bytes_total: u64,
    /// Bytes fetched and verified so far.
    pub bytes_verified: u64,
    /// Cache state.
    pub cache: CacheState,
    /// Files that failed their integrity check (`web_asset_integrity`).
    pub integrity_failures: u32,
}

/// One committed save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveSlot {
    /// Slot name.
    pub slot: String,
    /// Commit generation (increments per committed write).
    pub generation: u64,
    /// Committed size in bytes.
    pub bytes: u64,
}

/// `web.storage_status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Save backend.
    pub backend: StorageBackend,
    /// Committed saves (names and sizes only, never contents).
    pub committed: Vec<SaveSlot>,
    /// Writes started but not committed.
    pub pending_writes: u32,
    /// `StorageManager.estimate().quota`; `None` when the browser does not report it.
    pub quota_bytes: Option<u64>,
    /// `StorageManager.estimate().usage`; `None` when the browser does not report it.
    pub usage_bytes: Option<u64>,
    /// `StorageManager.persisted()`.
    pub persisted: bool,
    /// The last storage error code (`web_storage_quota`, ...), if any.
    pub last_error: Option<String>,
}

/// Page visibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Visible.
    Visible,
    /// Hidden (tab in the background, window minimized).
    Hidden,
}

/// Why the game is suspended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspendReason {
    /// The page is hidden.
    Hidden,
    /// The page was frozen or put in the back/forward cache.
    Frozen,
    /// The graphics context was lost and is being recovered.
    ContextLost,
    /// The game paused itself.
    Game,
}

/// `web.lifecycle_status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleStatus {
    /// Visibility.
    pub visibility: Visibility,
    /// Why the game is suspended, if it is.
    pub suspended: Option<SuspendReason>,
    /// Frames rendered.
    pub frames: u64,
    /// Fixed simulation steps run.
    pub fixed_steps: u64,
    /// Graphics context losses seen.
    pub context_losses: u32,
    /// Audio state.
    pub audio: AudioState,
    /// `navigator.userActivation.hasBeenActive`: a real (trusted) activation happened. Bridge
    /// input never sets it.
    pub user_activation: bool,
}

/// A transport's connection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// Not connected.
    Disconnected,
    /// Connecting.
    Connecting,
    /// Connected.
    Connected,
    /// The last attempt failed (`last_error`).
    Failed,
}

/// `web.network_status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NetworkStatus {
    /// The transport in use, if any.
    pub transport: Option<TransportKind>,
    /// Connection state.
    pub state: ConnectionState,
    /// The server's origin (scheme, host, port; never a path, query or credential).
    pub endpoint_origin: Option<String>,
    /// Smoothed round trip in milliseconds, once measured.
    pub rtt_ms: Option<f32>,
    /// Messages queued to send.
    pub queued_messages: u32,
    /// Bytes sent.
    pub bytes_sent: u64,
    /// Bytes received.
    pub bytes_received: u64,
    /// Last transport error code, if any.
    pub last_error: Option<String>,
}
