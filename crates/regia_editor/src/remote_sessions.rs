// SPDX-License-Identifier: MPL-2.0
//! Remote and separate-process profiling sessions, LAN discovery, shared device claims, and
//! external Tracy Profiler GUI hand-off (`book/agents/remote-profiling.md`, ADR-14889).
//!
//! This module owns the editor-side session and instance model shared across the Profiler, Output
//! Log, Console, and Tests tools:
//!
//! - **Instances and sessions**: each running Regia process with the agent enabled is tracked as a
//!   [`TrackedInstance`] carrying its [`InstanceReport`]. Instances started by one launch share a
//!   [`SessionRecord`]; standalone or manually added instances form one-instance sessions.
//!   Sessions group into four buckets ([`SessionGroup`]): this editor, the same user's launches on
//!   another machine, other users' sessions, and standalone instances.
//! - **Discovery**: opt-in LAN UDP ping/reply (off by default, never sent to or accepted from
//!   public addresses via [`is_lan_ip`], rate-limited to one ping every
//!   [`DISCOVERY_MIN_INTERVAL_MS`] ms), plus manual `host:port` additions and USB/ADB forwarded
//!   Android launches.
//! - **Selection and tool pins**: choosing one or more instances drives unpinned tools together
//!   (Profiler picker, merged uptime-ordered Log lines, Console command fan-out, Tests targeting).
//!   Any tool may be pinned to keep its current target set when the selection changes.
//! - **Tracy hand-off**: spawns the user-configured Tracy Profiler GUI executable (release
//!   `0.14.1`, matching `tracy-client-sys 0.30.0`) with `-a <host> -p <port>`, never through a
//!   shell. Instances built without the `tracy` feature are refused with [`TRACY_MISSING_REASON`].
//! - **Advisory device claims**: team coordination for shared phones and test PCs; claims lapse
//!   after [`CLAIM_LAPSE_MS`] (10 minutes) without a heartbeat.
//!
//! All time-dependent state transitions accept an explicit monotonic `now_ms: u64` so tests run
//! deterministically without sleeps or wall-clock assertions.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, UdpSocket};
use std::process::{Child, Command, Stdio};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::profiling::{DEFAULT_TRACY_PORT, TRACY_GUI_VERSION};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::viewport_agent::Handler;

/// Maximum number of live and lost instances kept in [`RemoteSessions`].
pub const MAX_INSTANCES: usize = 64;

/// Silence duration before a live instance is marked [`InstanceState::Lost`] (5 seconds).
pub const LOST_AFTER_MS: u64 = 5_000;

/// Time an instance stays [`InstanceState::Lost`] before removal (60 seconds).
pub const REMOVE_AFTER_LOST_MS: u64 = 60_000;

/// Minimum interval between outbound LAN discovery pings per editor (2 seconds).
pub const DISCOVERY_MIN_INTERVAL_MS: u64 = 2_000;

/// Time without a heartbeat before a shared device claim lapses (10 minutes).
pub const CLAIM_LAPSE_MS: u64 = 600_000;

/// Wire version for [`DiscoveryMessage`] datagrams.
pub const DISCOVERY_PROTOCOL_VERSION: u32 = 1;

/// Maximum serialized byte length of a [`DiscoveryMessage`] datagram.
pub const DISCOVERY_MAX_PACKET: usize = 16 * 1024;

/// Editor preference key holding the Tracy Profiler GUI executable path (owner-only).
pub const TRACY_PATH_PREF: &str = "profiling.tracy_path";

/// Editor preference key enabling opt-in LAN instance discovery (off by default).
pub const LAN_DISCOVERY_PREF: &str = "profiling.lan_discovery";

/// Exact message reported when an instance lacks the compiled-in `tracy` feature.
pub const TRACY_MISSING_REASON: &str = "build without Tracy; relaunch with Profiling: Tracy";

/// Install documentation reference returned when [`TRACY_PATH_PREF`] is unset.
pub const TRACY_INSTALL_DOC: &str = "book/agents/remote-profiling.md";

/// Lowercase ASCII error codes returned by the remote profiling session agent methods.
pub mod codes {
    /// Invalid or missing parameter.
    pub const BAD_PARAM: &str = "session_bad_param";
    /// Named instance id is not present in the session list.
    pub const INSTANCE_NOT_FOUND: &str = "session_instance_not_found";
    /// Instance was built without the `tracy` feature.
    pub const TRACY_NOT_ENABLED: &str = "tracy_not_enabled";
    /// User preference `profiling.tracy_path` is empty or unset.
    pub const TRACY_PATH_UNSET: &str = "tracy_path_unset";
    /// Spawning the configured Tracy GUI executable failed.
    pub const TRACY_SPAWN_FAILED: &str = "tracy_spawn_failed";
    /// Target device is currently claimed by another user.
    pub const DEVICE_ALREADY_CLAIMED: &str = "device_already_claimed";
    /// Attempted to release a device that is not claimed by the requester.
    pub const DEVICE_NOT_CLAIMED: &str = "device_not_claimed";
    /// Unsupported `editor.device_claim` action (expected `claim` or `release`).
    pub const DEVICE_BAD_ACTION: &str = "device_bad_action";
    /// Connecting the Profiler panel worker to a selected remote instance failed.
    pub const PROFILER_CONNECT_FAILED: &str = "session_profiler_connect_failed";

    /// All error codes, checked against `book/agents/remote-profiling.md`.
    pub const ALL: &[&str] = &[
        BAD_PARAM,
        INSTANCE_NOT_FOUND,
        TRACY_NOT_ENABLED,
        TRACY_PATH_UNSET,
        TRACY_SPAWN_FAILED,
        DEVICE_ALREADY_CLAIMED,
        DEVICE_NOT_CLAIMED,
        DEVICE_BAD_ACTION,
        PROFILER_CONNECT_FAILED,
    ];
}

fn err(code: i64, reason: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, reason, message, "see book/agents/remote-profiling.md")
}

/// Build configuration reported by a running Regia process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildKind {
    /// Unoptimized debug build.
    Debug,
    /// Development build with the agent server enabled.
    #[default]
    Dev,
    /// Shipping build with the agent server explicitly compiled in.
    ShippingWithAgent,
}

impl BuildKind {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Dev => "dev",
            Self::ShippingWithAgent => "shipping-with-agent",
        }
    }

    /// Parses a build kind string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "debug" => Some(Self::Debug),
            "dev" => Some(Self::Dev),
            "shipping-with-agent" => Some(Self::ShippingWithAgent),
            _ => None,
        }
    }
}

/// Reachability lifecycle of a tracked game instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    /// Answering pings or actively managed by this editor.
    Live,
    /// Missed replies for at least [`LOST_AFTER_MS`] (shown greyed in UI).
    Lost,
    /// Exceeded [`REMOVE_AFTER_LOST_MS`] while lost and pruned from active tracking.
    Removed,
}

impl InstanceState {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Lost => "lost",
            Self::Removed => "removed",
        }
    }
}

/// Lifecycle of a session grouping one or more instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// At least one member instance is [`InstanceState::Live`].
    Active,
    /// No member instance is currently live.
    Ended,
}

impl SessionState {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Ended => "ended",
        }
    }
}

/// Which of the four Sessions browser buckets a session belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionGroup {
    /// Launched or hosted by this editor process.
    ThisEditor,
    /// Same host user on another machine or editor instance.
    MyOtherLaunches,
    /// Another user's multi-instance or remote launch session.
    OtherUsers,
    /// Standalone instance started outside an editor session (including manual entries).
    Standalone,
}

impl SessionGroup {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThisEditor => "this_editor",
            Self::MyOtherLaunches => "my_other_launches",
            Self::OtherUsers => "other_users",
            Self::Standalone => "standalone",
        }
    }
}

/// How the editor learned about an instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceOrigin {
    /// The editor's own in-process play world.
    InEditorPlay,
    /// A separate process or device launched by this editor.
    #[default]
    Launched,
    /// Discovered via opt-in LAN discovery ping/reply.
    Discovered,
    /// Added manually by `host:port`.
    Manual,
    /// Reached over an attached Android device's ADB port forward.
    AdbForwarded,
}

impl InstanceOrigin {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InEditorPlay => "in_editor_play",
            Self::Launched => "launched",
            Self::Discovered => "discovered",
            Self::Manual => "manual",
            Self::AdbForwarded => "adb_forwarded",
        }
    }
}

/// Profiling mode attached to a launch or launch profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfilingMode {
    /// Standard launch with no extra profiling setup.
    #[default]
    Off,
    /// Start with the agent enabled and focus the editor Profiler panel on the new session.
    EditorProfiler,
    /// Build a dev binary with the `tracy` feature, assign a unique `TRACY_PORT`, and report it.
    Tracy,
}

impl ProfilingMode {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::EditorProfiler => "editor_profiler",
            Self::Tracy => "tracy",
        }
    }

    /// Parses `"off"`, `"editor_profiler"` (or `"editor profiler"`), or `"tracy"`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "editor_profiler" | "editor profiler" | "editor-profiler" => Some(Self::EditorProfiler),
            "tracy" => Some(Self::Tracy),
            _ => None,
        }
    }
}

/// Editor tool whose target instances follow the session selection unless pinned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// The Profiler panel (`profiler_panel`).
    Profiler,
    /// The Output Log panel (`log_panel`).
    Log,
    /// The Console command runner (`console`).
    Console,
    /// The Functional Tests panel (`tests_panel`).
    Tests,
}

impl ToolKind {
    /// All supported tool kinds in stable display order.
    pub const ALL: [Self; 4] = [Self::Profiler, Self::Log, Self::Console, Self::Tests];

    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Profiler => "profiler",
            Self::Log => "log",
            Self::Console => "console",
            Self::Tests => "tests",
        }
    }

    /// Parses a tool kind string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "profiler" => Some(Self::Profiler),
            "log" => Some(Self::Log),
            "console" => Some(Self::Console),
            "tests" => Some(Self::Tests),
            _ => None,
        }
    }
}

/// Advisory claim state of a shared test device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClaimState {
    /// No active claim holds the device.
    Free,
    /// Claimed by this editor's user.
    ClaimedByMe,
    /// Claimed by another user; launches from this editor are refused.
    ClaimedByOther,
    /// Claim expired after [`CLAIM_LAPSE_MS`] without a heartbeat.
    Lapsed,
}

impl DeviceClaimState {
    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::ClaimedByMe => "claimed_by_me",
            Self::ClaimedByOther => "claimed_by_other",
            Self::Lapsed => "lapsed",
        }
    }
}

/// Outcome of the most recent Tracy Profiler GUI hand-off attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TracyHandoffState {
    /// The target instance cannot open in Tracy (missing feature or unset executable).
    Unavailable {
        /// Human-readable reason.
        reason: String,
    },
    /// Ready to spawn for the selected Tracy-enabled instance.
    Ready,
    /// Tracy GUI was spawned successfully.
    Spawned {
        /// Exact program and argument vector passed to the OS.
        command: Vec<String>,
    },
    /// Spawning the Tracy GUI executable failed.
    SpawnFailed {
        /// Exact program and argument vector tried.
        command: Vec<String>,
        /// OS error message.
        error: String,
    },
}

/// Identity and capability snapshot reported by one running Regia process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceReport {
    /// Random identifier generated once per process start.
    pub instance_id: String,
    /// Session identifier grouping instances of one launch.
    pub session_id: String,
    /// Human-readable instance label (e.g. `"Server"`, `"Client 1"`).
    pub name: String,
    /// Name of the running project.
    pub project_name: String,
    /// Build flavor (`debug`, `dev`, or `shipping-with-agent`).
    pub build_kind: BuildKind,
    /// Operating system / platform tag (`linux`, `windows`, `android`, `macos`).
    pub platform: String,
    /// Machine or device display name (hostname or ADB serial).
    pub device_name: String,
    /// Host OS user who started the instance.
    pub host_user: String,
    /// Currently loaded level path.
    pub level: String,
    /// Monotonic process uptime in milliseconds.
    pub uptime_ms: u64,
    /// Whether this binary was compiled with the `tracy` profiling feature.
    pub tracy: bool,
    /// Tracy TCP listen port when [`Self::tracy`] is true.
    pub tracy_port: Option<u16>,
    /// Agent endpoint (`ws://host:port`, `host:port`, or `in-process:pie`).
    pub address: String,
    /// Optional agent bearer token (kept locally; never serialized onto the wire or JSON reports).
    #[serde(default, skip_serializing)]
    pub token: Option<String>,
    /// How this instance entered the session registry.
    #[serde(default)]
    pub origin: InstanceOrigin,
}

impl InstanceReport {
    /// Serializes public report fields to JSON (never includes [`Self::token`]).
    #[must_use]
    pub fn to_public_json(&self) -> Value {
        json!({
            "instance_id": self.instance_id,
            "session_id": self.session_id,
            "name": self.name,
            "project_name": self.project_name,
            "build_kind": self.build_kind.as_str(),
            "platform": self.platform,
            "device_name": self.device_name,
            "host_user": self.host_user,
            "level": self.level,
            "uptime_ms": self.uptime_ms,
            "tracy": self.tracy,
            "tracy_port": self.tracy_port,
            "address": self.address,
            "origin": self.origin.as_str(),
        })
    }
}

/// Live tracking entry for one [`InstanceReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedInstance {
    /// Latest reported identity and capabilities.
    pub report: InstanceReport,
    /// Current reachability state.
    pub state: InstanceState,
    /// Monotonic timestamp (`now_ms`) of the latest reply or registration.
    pub last_seen_ms: u64,
    /// Timestamp when the instance entered [`InstanceState::Lost`], if lost.
    pub lost_since_ms: Option<u64>,
    /// Last validation or connection error (preserved for invalid/unreachable manual entries).
    pub error: Option<String>,
}

/// A session grouping instances created by one launch (or a single standalone instance).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// Stable session identifier.
    pub session_id: String,
    /// Human-readable label shown in the Sessions browser.
    pub label: String,
    /// Which of the four groups this session appears under.
    pub group: SessionGroup,
    /// Host user owning the session.
    pub host_user: String,
    /// Primary host or device name.
    pub device_name: String,
    /// True when this editor started the session.
    pub started_by_this_editor: bool,
    /// Member instance ids in insertion order.
    pub instance_ids: Vec<String>,
    /// Active when any member is live; ended otherwise.
    pub state: SessionState,
}

/// Advisory claim record for a shared remote device (phone or test PC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceClaim {
    /// Device identifier (ADB serial or hostname).
    pub device: String,
    /// Hostname of the claiming editor.
    pub host: String,
    /// User name holding the claim.
    pub user: String,
    /// Monotonic timestamp when the claim was taken.
    pub claimed_at_ms: u64,
    /// Monotonic timestamp of the latest heartbeat.
    pub last_heartbeat_ms: u64,
    /// True once explicitly released.
    pub released: bool,
}

impl DeviceClaim {
    /// Evaluates the claim state relative to `local_user`, `now_ms`, and `lapse_ms`.
    #[must_use]
    pub fn state(&self, local_user: &str, now_ms: u64, lapse_ms: u64) -> DeviceClaimState {
        if self.released {
            return DeviceClaimState::Free;
        }
        if now_ms.saturating_sub(self.last_heartbeat_ms) >= lapse_ms {
            return DeviceClaimState::Lapsed;
        }
        if self.user == local_user {
            DeviceClaimState::ClaimedByMe
        } else {
            DeviceClaimState::ClaimedByOther
        }
    }
}

/// Additive, versioned LAN discovery and device-claim wire messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiscoveryMessage {
    /// Discovery ping broadcast on the LAN naming the sending user.
    Ping {
        /// Wire version ([`DISCOVERY_PROTOCOL_VERSION`]).
        version: u32,
        /// Sending editor's OS user name.
        sender_user: String,
        /// Sending editor's hostname.
        sender_host: String,
        /// Optional project name filter.
        project: String,
    },
    /// Reply from a live Regia instance containing its report.
    Reply {
        /// Wire version ([`DISCOVERY_PROTOCOL_VERSION`]).
        version: u32,
        /// Live instance snapshot.
        report: InstanceReport,
    },
    /// Advisory announcement claiming a shared device.
    DeviceClaim {
        /// Wire version ([`DISCOVERY_PROTOCOL_VERSION`]).
        version: u32,
        /// Device identifier.
        device: String,
        /// Claiming host.
        host: String,
        /// Claiming user.
        user: String,
    },
    /// Advisory heartbeat refreshing an existing device claim.
    DeviceHeartbeat {
        /// Wire version ([`DISCOVERY_PROTOCOL_VERSION`]).
        version: u32,
        /// Device identifier.
        device: String,
        /// Claiming host.
        host: String,
        /// Claiming user.
        user: String,
    },
    /// Advisory announcement releasing a shared device claim.
    DeviceRelease {
        /// Wire version ([`DISCOVERY_PROTOCOL_VERSION`]).
        version: u32,
        /// Device identifier.
        device: String,
        /// Releasing host.
        host: String,
        /// Releasing user.
        user: String,
    },
}

impl DiscoveryMessage {
    /// Constructs a v1 discovery reply for `report`.
    #[must_use]
    pub fn reply(mut report: InstanceReport) -> Self {
        report.token = None;
        Self::Reply {
            version: DISCOVERY_PROTOCOL_VERSION,
            report,
        }
    }

    /// Encodes the message into bounded UTF-8 JSON bytes.
    ///
    /// # Errors
    /// Serialization error or payload exceeding [`DISCOVERY_MAX_PACKET`].
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() > DISCOVERY_MAX_PACKET {
            return Err(format!(
                "discovery packet too large ({} > {DISCOVERY_MAX_PACKET} bytes)",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    /// Decodes and version-checks a discovery datagram.
    ///
    /// # Errors
    /// Oversized payload, malformed JSON, or unsupported protocol version.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > DISCOVERY_MAX_PACKET {
            return Err("discovery packet exceeds size limit".into());
        }
        let msg: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let version = match &msg {
            Self::Ping { version, .. }
            | Self::Reply { version, .. }
            | Self::DeviceClaim { version, .. }
            | Self::DeviceHeartbeat { version, .. }
            | Self::DeviceRelease { version, .. } => *version,
        };
        if version != DISCOVERY_PROTOCOL_VERSION {
            return Err(format!("unsupported discovery version {version}"));
        }
        Ok(msg)
    }
}

/// Returns `true` only for loopback, RFC 1918 private, or link-local LAN addresses.
/// Public internet addresses always return `false`.
#[must_use]
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Nonblocking LAN-only UDP transport for [`DiscoveryMessage`] datagrams.
pub struct DiscoverySocket {
    socket: UdpSocket,
}

impl DiscoverySocket {
    /// Binds a nonblocking UDP socket on a LAN address.
    ///
    /// # Errors
    /// Refuses non-LAN bind addresses (other than unspecified `0.0.0.0` / `::`) or OS bind errors.
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        if !addr.ip().is_unspecified() && !is_lan_ip(addr.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "discovery socket refuses public address",
            ));
        }
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket })
    }

    /// Returns the socket's bound local address.
    ///
    /// # Errors
    /// OS socket error.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Sends a discovery message to a LAN destination. Public destinations are refused.
    ///
    /// # Errors
    /// Non-LAN target, oversized packet, or OS socket error.
    pub fn send(&self, msg: &DiscoveryMessage, to: SocketAddr) -> io::Result<()> {
        if !is_lan_ip(to.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to send discovery traffic to public address",
            ));
        }
        let bytes = msg
            .encode()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.socket.send_to(&bytes, to).map(|_| ())
    }

    /// Receives one discovery message from a LAN sender. Non-LAN or malformed datagrams are
    /// silently ignored (`Ok(None)`).
    ///
    /// # Errors
    /// OS socket error other than `WouldBlock`.
    pub fn try_recv(&self) -> io::Result<Option<(DiscoveryMessage, SocketAddr)>> {
        let mut buf = [0u8; DISCOVERY_MAX_PACKET];
        match self.socket.recv_from(&mut buf) {
            Ok((len, from)) => {
                if !is_lan_ip(from.ip()) {
                    return Ok(None);
                }
                match DiscoveryMessage::decode(&buf[..len]) {
                    Ok(msg) => Ok(Some((msg, from))),
                    Err(_) => Ok(None),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Cargo arguments and environment variables computed for a profiled launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchProfilingPlan {
    /// Selected profiling mode.
    pub mode: ProfilingMode,
    /// Session id propagated via `REGIA_SESSION_ID`.
    pub session_id: String,
    /// Assigned Tracy listen port when `mode == ProfilingMode::Tracy`.
    pub tracy_port: Option<u16>,
    /// Extra arguments appended to `cargo build` (e.g. `["--features", "tracy"]`).
    pub cargo_args: Vec<String>,
    /// Environment variables passed to the launched child process.
    pub env: BTreeMap<String, String>,
}

/// Allocates a distinct TCP listen port for a Tracy-enabled instance on the local host,
/// starting from [`DEFAULT_TRACY_PORT`] (`8086`) and skipping any port in `used_ports` or
/// currently bound on `127.0.0.1`. Inserts the chosen port into `used_ports`.
#[must_use]
pub fn allocate_tracy_port(used_ports: &mut BTreeSet<u16>) -> u16 {
    for offset in 0..256u16 {
        let candidate = DEFAULT_TRACY_PORT.saturating_add(offset);
        if candidate == 0 || used_ports.contains(&candidate) {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", candidate)).is_ok() {
            used_ports.insert(candidate);
            return candidate;
        }
    }
    if let Ok(listener) = TcpListener::bind(("127.0.0.1", 0))
        && let Ok(addr) = listener.local_addr()
    {
        let port = addr.port();
        used_ports.insert(port);
        return port;
    }
    let fallback = used_ports
        .iter()
        .next_back()
        .copied()
        .unwrap_or(DEFAULT_TRACY_PORT)
        .saturating_add(1)
        .max(DEFAULT_TRACY_PORT);
    used_ports.insert(fallback);
    fallback
}

/// Builds the cargo arguments and environment variables needed to launch a game under `mode`.
#[must_use]
pub fn build_launch_profiling_plan(
    mode: ProfilingMode,
    session_id: &str,
    tracy_port: u16,
) -> LaunchProfilingPlan {
    let mut cargo_args = Vec::new();
    let mut env = BTreeMap::new();
    env.insert("REGIA_SESSION_ID".to_owned(), session_id.to_owned());
    let assigned_port = match mode {
        ProfilingMode::Off => None,
        ProfilingMode::EditorProfiler => {
            env.insert("REGIA_AGENT_ENABLE".to_owned(), "1".to_owned());
            None
        }
        ProfilingMode::Tracy => {
            cargo_args.push("--features".to_owned());
            cargo_args.push("tracy".to_owned());
            env.insert("REGIA_AGENT_ENABLE".to_owned(), "1".to_owned());
            env.insert("TRACY_PORT".to_owned(), tracy_port.to_string());
            Some(tracy_port)
        }
    };
    LaunchProfilingPlan {
        mode,
        session_id: session_id.to_owned(),
        tracy_port: assigned_port,
        cargo_args,
        env,
    }
}

/// One log line merged from a selected instance, tagged and ordered by instance uptime rather
/// than cross-host wall clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedLogLine {
    /// Originating instance id.
    pub instance_id: String,
    /// Display name tag shown in the Output Log.
    pub instance_name: String,
    /// Process uptime in milliseconds on that instance.
    pub uptime_ms: u64,
    /// Log level (`INFO`, `WARN`, `ERROR`, ...).
    pub level: String,
    /// Log target module.
    pub target: String,
    /// Log message text.
    pub message: String,
}

impl MergedLogLine {
    /// Formats the line prefixed with its `[instance_name]` tag and uptime.
    #[must_use]
    pub fn tagged_line(&self) -> String {
        format!(
            "[{}] (+{}ms) {} {}: {}",
            self.instance_name, self.uptime_ms, self.level, self.target, self.message
        )
    }
}

/// Filters raw `(instance_id, instance_name, uptime_ms, level, target, message)` records to the
/// `selected_ids` set and orders them deterministically by uptime and instance name (never by
/// cross-host wall clock).
#[must_use]
pub fn merge_instance_logs(
    records: &[(&str, &str, u64, &str, &str, &str)],
    selected_ids: &BTreeSet<String>,
) -> Vec<MergedLogLine> {
    let mut out: Vec<MergedLogLine> = records
        .iter()
        .filter(|(id, ..)| selected_ids.contains(*id))
        .map(|(id, name, uptime_ms, level, target, msg)| MergedLogLine {
            instance_id: (*id).to_owned(),
            instance_name: (*name).to_owned(),
            uptime_ms: *uptime_ms,
            level: (*level).to_owned(),
            target: (*target).to_owned(),
            message: (*msg).to_owned(),
        })
        .collect();
    out.sort_by(|a, b| {
        a.uptime_ms
            .cmp(&b.uptime_ms)
            .then_with(|| a.instance_name.cmp(&b.instance_name))
            .then_with(|| a.instance_id.cmp(&b.instance_id))
    });
    out
}

/// Separate per-instance reply returned by [`fan_out_console_command`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConsoleInstanceReply {
    /// Target instance id.
    pub instance_id: String,
    /// Target instance display name.
    pub instance_name: String,
    /// Command reply or error string for this instance.
    pub result: Result<Value, String>,
}

/// Sends a console command `line` to every effective Console target instance and collects each
/// instance's answer separately.
pub fn fan_out_console_command<F>(
    sessions: &RemoteSessions,
    line: &str,
    mut execute: F,
) -> Vec<ConsoleInstanceReply>
where
    F: FnMut(&TrackedInstance, &str) -> Result<Value, String>,
{
    sessions
        .effective_targets(ToolKind::Console)
        .into_iter()
        .map(|inst| ConsoleInstanceReply {
            instance_id: inst.report.instance_id.clone(),
            instance_name: inst.report.name.clone(),
            result: execute(inst, line),
        })
        .collect()
}

/// Parses an instance address (`host:port` or `ws://host:port`) into `(host, port)`.
/// Only LAN/loopback IP addresses are accepted for direct connection.
///
/// # Errors
/// Malformed host/port, port 0, or non-LAN public IP address.
pub fn parse_instance_socket_addr(address: &str) -> Result<SocketAddr, String> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err("address must not be empty".into());
    }
    let without_scheme = trimmed
        .strip_prefix("ws://")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    let addr: SocketAddr = without_scheme
        .parse()
        .map_err(|_| format!("`{trimmed}` is not a valid host:port socket address"))?;
    if addr.port() == 0 {
        return Err(format!("`{trimmed}` has port 0"));
    }
    if !is_lan_ip(addr.ip()) {
        return Err(format!("`{trimmed}` is not a private LAN or loopback address"));
    }
    Ok(addr)
}

fn default_local_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "local".to_owned())
}

fn default_local_host() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "localhost".to_owned())
}

/// Editor-wide registry of remote and separate-process sessions, discovery state, selection,
/// per-tool pins, shared device claims, and Tracy hand-off state.
///
/// View and session state only: never pushed onto the undo stack.
#[derive(Resource)]
pub struct RemoteSessions {
    local_user: String,
    local_host: String,
    discovery_enabled: bool,
    last_ping_ms: Option<u64>,
    claim_lapse_ms: u64,
    sessions: BTreeMap<String, SessionRecord>,
    instances: BTreeMap<String, TrackedInstance>,
    selected: Vec<String>,
    tool_pins: BTreeMap<ToolKind, Vec<String>>,
    device_claims: BTreeMap<String, DeviceClaim>,
    profile_profiling: BTreeMap<String, ProfilingMode>,
    used_tracy_ports: BTreeSet<u16>,
    last_tracy_handoff: Option<TracyHandoffState>,
    last_tracy_child: Option<Child>,
    manual_seq: u64,
    clock_ms: u64,
}

impl Default for RemoteSessions {
    fn default() -> Self {
        Self::with_identity(default_local_user(), default_local_host())
    }
}

/// Agent token and Tracy fields recorded with an ADB-forwarded Android instance.
///
/// Grouped so [`RemoteSessions::record_adb_forwarded_instance`] stays within the argument limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbForwardedAgent {
    /// Optional bearer token. Never written into public JSON reports.
    pub token: Option<String>,
    /// Whether the instance binary includes the `tracy` feature.
    pub tracy: bool,
    /// Tracy listen port when [`Self::tracy`] is true.
    pub tracy_port: Option<u16>,
}

impl RemoteSessions {
    /// Creates an empty session registry tagged with an explicit local user and host name.
    #[must_use]
    pub fn with_identity(local_user: impl Into<String>, local_host: impl Into<String>) -> Self {
        Self {
            local_user: local_user.into(),
            local_host: local_host.into(),
            discovery_enabled: false,
            last_ping_ms: None,
            claim_lapse_ms: CLAIM_LAPSE_MS,
            sessions: BTreeMap::new(),
            instances: BTreeMap::new(),
            selected: Vec::new(),
            tool_pins: BTreeMap::new(),
            device_claims: BTreeMap::new(),
            profile_profiling: BTreeMap::new(),
            used_tracy_ports: BTreeSet::new(),
            last_tracy_handoff: None,
            last_tracy_child: None,
            manual_seq: 0,
            clock_ms: 0,
        }
    }

    /// Local editor OS user name.
    #[must_use]
    pub fn local_user(&self) -> &str {
        &self.local_user
    }

    /// Local editor hostname.
    #[must_use]
    pub fn local_host(&self) -> &str {
        &self.local_host
    }

    /// Whether opt-in LAN discovery is enabled (off by default).
    #[must_use]
    pub const fn discovery_enabled(&self) -> bool {
        self.discovery_enabled
    }

    /// Turns opt-in LAN discovery on or off.
    pub fn set_discovery_enabled(&mut self, on: bool) {
        self.discovery_enabled = on;
    }

    /// Overrides the claim lapse window (useful for deterministic shortened-clock tests).
    pub fn set_claim_lapse_ms(&mut self, lapse_ms: u64) {
        self.claim_lapse_ms = lapse_ms.max(1);
    }

    /// Configured profiling mode for a named launch profile (defaults to [`ProfilingMode::Off`]).
    #[must_use]
    pub fn profile_profiling_mode(&self, profile_name: &str) -> ProfilingMode {
        self.profile_profiling
            .get(profile_name)
            .copied()
            .unwrap_or(ProfilingMode::Off)
    }

    /// Sets the profiling mode for a named launch profile without altering frozen
    /// `config/launch_profiles.ron`.
    pub fn set_profile_profiling_mode(&mut self, profile_name: impl Into<String>, mode: ProfilingMode) {
        let name = profile_name.into();
        if mode == ProfilingMode::Off {
            self.profile_profiling.remove(&name);
        } else {
            self.profile_profiling.insert(name, mode);
        }
    }

    /// Allocates a unique Tracy listen port on this host for a launched instance.
    pub fn next_tracy_port(&mut self) -> u16 {
        allocate_tracy_port(&mut self.used_tracy_ports)
    }

    /// Registers a launch session owned by this editor before its instances connect.
    pub fn register_local_session(&mut self, session_id: impl Into<String>, label: impl Into<String>) {
        let session_id = session_id.into();
        self.sessions
            .entry(session_id.clone())
            .or_insert_with(|| SessionRecord {
                session_id,
                label: label.into(),
                group: SessionGroup::ThisEditor,
                host_user: self.local_user.clone(),
                device_name: self.local_host.clone(),
                started_by_this_editor: true,
                instance_ids: Vec::new(),
                state: SessionState::Ended,
            });
    }

    /// Classifies a session into one of the four browser buckets.
    fn classify_group(&self, report: &InstanceReport, started_by_this_editor: bool) -> SessionGroup {
        if started_by_this_editor
            || matches!(
                report.origin,
                InstanceOrigin::InEditorPlay | InstanceOrigin::Launched | InstanceOrigin::AdbForwarded
            )
        {
            return SessionGroup::ThisEditor;
        }
        if report.origin == InstanceOrigin::Manual || report.session_id == report.instance_id {
            return SessionGroup::Standalone;
        }
        if report.host_user == self.local_user {
            SessionGroup::MyOtherLaunches
        } else {
            SessionGroup::OtherUsers
        }
    }

    /// Inserts or refreshes a live instance report at `now_ms`.
    /// Enforces [`MAX_INSTANCES`] by ignoring new instances when full (while still refreshing
    /// already-tracked ones).
    pub fn record_instance(&mut self, report: InstanceReport, now_ms: u64) -> bool {
        self.clock_ms = self.clock_ms.max(now_ms);
        let id = report.instance_id.clone();
        if !self.instances.contains_key(&id) && self.instances.len() >= MAX_INSTANCES {
            return false;
        }
        let sid = if report.session_id.is_empty() {
            id.clone()
        } else {
            report.session_id.clone()
        };
        let started_local = self.sessions.get(&sid).is_some_and(|s| s.started_by_this_editor)
            || matches!(
                report.origin,
                InstanceOrigin::InEditorPlay | InstanceOrigin::Launched | InstanceOrigin::AdbForwarded
            );
        let group = self.classify_group(&report, started_local);
        let label = if sid == id {
            report.name.clone()
        } else {
            format!("{} ({})", report.project_name, sid)
        };
        let session = self.sessions.entry(sid.clone()).or_insert_with(|| SessionRecord {
            session_id: sid.clone(),
            label,
            group,
            host_user: report.host_user.clone(),
            device_name: report.device_name.clone(),
            started_by_this_editor: started_local,
            instance_ids: Vec::new(),
            state: SessionState::Active,
        });
        if !session.instance_ids.contains(&id) {
            session.instance_ids.push(id.clone());
        }
        session.state = SessionState::Active;
        self.instances.insert(
            id,
            TrackedInstance {
                report,
                state: InstanceState::Live,
                last_seen_ms: now_ms,
                lost_since_ms: None,
                error: None,
            },
        );
        true
    }

    /// Advances instance reachability timers (`Live -> Lost -> Removed`) and session states.
    pub fn tick(&mut self, now_ms: u64) {
        self.clock_ms = self.clock_ms.max(now_ms);
        let mut to_remove = Vec::new();
        for (id, inst) in &mut self.instances {
            // Manual entries with errors stay listed until removed by the user.
            if inst.report.origin == InstanceOrigin::Manual && inst.error.is_some() {
                continue;
            }
            match inst.state {
                InstanceState::Live => {
                    if now_ms.saturating_sub(inst.last_seen_ms) >= LOST_AFTER_MS {
                        inst.state = InstanceState::Lost;
                        inst.lost_since_ms = Some(now_ms);
                    }
                }
                InstanceState::Lost => {
                    let lost_at = inst.lost_since_ms.unwrap_or(inst.last_seen_ms);
                    if now_ms.saturating_sub(lost_at) >= REMOVE_AFTER_LOST_MS {
                        inst.state = InstanceState::Removed;
                        to_remove.push(id.clone());
                    }
                }
                InstanceState::Removed => {
                    to_remove.push(id.clone());
                }
            }
        }
        for id in to_remove {
            self.instances.remove(&id);
            self.selected.retain(|s| s != &id);
            for pinned in self.tool_pins.values_mut() {
                pinned.retain(|s| s != &id);
            }
            for session in self.sessions.values_mut() {
                session.instance_ids.retain(|s| s != &id);
            }
        }
        // Recompute session states and prune empty non-local sessions.
        let mut empty_non_local = Vec::new();
        for (sid, session) in &mut self.sessions {
            let any_live = session.instance_ids.iter().any(|id| {
                self.instances
                    .get(id)
                    .is_some_and(|inst| inst.state == InstanceState::Live)
            });
            session.state = if any_live {
                SessionState::Active
            } else {
                SessionState::Ended
            };
            if session.instance_ids.is_empty() && !session.started_by_this_editor {
                empty_non_local.push(sid.clone());
            }
        }
        for sid in empty_non_local {
            self.sessions.remove(&sid);
        }
    }

    /// Builds an outbound discovery ping if discovery is enabled and the rate limit
    /// ([`DISCOVERY_MIN_INTERVAL_MS`]) permits it.
    pub fn try_build_ping(&mut self, now_ms: u64, project: &str) -> Option<DiscoveryMessage> {
        self.clock_ms = self.clock_ms.max(now_ms);
        if !self.discovery_enabled {
            return None;
        }
        if let Some(last) = self.last_ping_ms
            && now_ms.saturating_sub(last) < DISCOVERY_MIN_INTERVAL_MS
        {
            return None;
        }
        self.last_ping_ms = Some(now_ms);
        Some(DiscoveryMessage::Ping {
            version: DISCOVERY_PROTOCOL_VERSION,
            sender_user: self.local_user.clone(),
            sender_host: self.local_host.clone(),
            project: project.to_owned(),
        })
    }

    /// Processes an incoming discovery or device-claim message from `sender_ip` at `now_ms`.
    /// Returns `true` when accepted and applied.
    pub fn handle_discovery_message(
        &mut self,
        msg: DiscoveryMessage,
        sender_ip: IpAddr,
        now_ms: u64,
    ) -> bool {
        self.clock_ms = self.clock_ms.max(now_ms);
        if !is_lan_ip(sender_ip) {
            return false;
        }
        match msg {
            DiscoveryMessage::Reply { mut report, .. } => {
                if !self.discovery_enabled {
                    return false;
                }
                report.origin = InstanceOrigin::Discovered;
                report.token = None;
                self.record_instance(report, now_ms)
            }
            DiscoveryMessage::DeviceClaim {
                device, host, user, ..
            } => {
                let _ = self.claim_device(&device, &user, &host, now_ms);
                true
            }
            DiscoveryMessage::DeviceHeartbeat {
                device, host, user, ..
            } => {
                self.heartbeat_device(&device, &user, &host, now_ms);
                true
            }
            DiscoveryMessage::DeviceRelease { device, user, .. } => {
                let _ = self.release_device(&device, &user, now_ms);
                true
            }
            DiscoveryMessage::Ping { .. } => false,
        }
    }

    /// Adds a manual `host:port` entry. Invalid or unreachable entries stay listed with their
    /// error so the user can inspect or fix them.
    pub fn add_manual_address(
        &mut self,
        address: &str,
        token: Option<String>,
        name: Option<String>,
        now_ms: u64,
    ) -> TrackedInstance {
        self.clock_ms = self.clock_ms.max(now_ms);
        self.manual_seq += 1;
        let id = format!("manual-{}", self.manual_seq);
        let display_name = name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("Manual {address}"));
        let parsed = parse_instance_socket_addr(address);
        let (state, error, normalized_addr) = match parsed {
            Ok(sock) => (InstanceState::Live, None, format!("ws://{sock}")),
            Err(reason) => (InstanceState::Lost, Some(reason), address.trim().to_owned()),
        };
        let report = InstanceReport {
            instance_id: id.clone(),
            session_id: id.clone(),
            name: display_name.clone(),
            project_name: String::new(),
            build_kind: BuildKind::Dev,
            platform: String::new(),
            device_name: normalized_addr.clone(),
            host_user: self.local_user.clone(),
            level: String::new(),
            uptime_ms: 0,
            tracy: false,
            tracy_port: None,
            address: normalized_addr,
            token,
            origin: InstanceOrigin::Manual,
        };
        let tracked = TrackedInstance {
            report: report.clone(),
            state,
            last_seen_ms: now_ms,
            lost_since_ms: (state == InstanceState::Lost).then_some(now_ms),
            error,
        };
        if self.instances.len() < MAX_INSTANCES {
            self.sessions.insert(
                id.clone(),
                SessionRecord {
                    session_id: id.clone(),
                    label: display_name,
                    group: SessionGroup::Standalone,
                    host_user: self.local_user.clone(),
                    device_name: report.device_name,
                    started_by_this_editor: false,
                    instance_ids: vec![id.clone()],
                    state: if state == InstanceState::Live {
                        SessionState::Active
                    } else {
                        SessionState::Ended
                    },
                },
            );
            self.instances.insert(id, tracked.clone());
        }
        tracked
    }

    /// Registers or updates an attached Android device instance reached via ADB port forwarding.
    pub fn record_adb_forwarded_instance(
        &mut self,
        device_serial: &str,
        host_port: u16,
        session_id: &str,
        project_name: &str,
        agent: AdbForwardedAgent,
        now_ms: u64,
    ) -> String {
        let instance_id = format!("adb-{device_serial}-{host_port}");
        let report = InstanceReport {
            instance_id: instance_id.clone(),
            session_id: session_id.to_owned(),
            name: format!("Android ({device_serial})"),
            project_name: project_name.to_owned(),
            build_kind: BuildKind::Dev,
            platform: "android".to_owned(),
            device_name: device_serial.to_owned(),
            host_user: self.local_user.clone(),
            level: String::new(),
            uptime_ms: 0,
            tracy: agent.tracy,
            tracy_port: agent.tracy_port,
            address: format!("ws://127.0.0.1:{host_port}"),
            token: agent.token,
            origin: InstanceOrigin::AdbForwarded,
        };
        self.record_instance(report, now_ms);
        instance_id
    }

    /// Selects a subset of tracked instances.
    ///
    /// # Errors
    /// Returns the unknown instance id when any requested id is missing.
    pub fn select_instances(&mut self, ids: &[String]) -> Result<(), String> {
        let mut deduped = Vec::with_capacity(ids.len());
        for id in ids {
            if !self.instances.contains_key(id) {
                return Err(format!("unknown instance `{id}`"));
            }
            if !deduped.contains(id) {
                deduped.push(id.clone());
            }
        }
        self.selected = deduped;
        Ok(())
    }

    /// Currently selected instance ids.
    #[must_use]
    pub fn selected_ids(&self) -> &[String] {
        &self.selected
    }

    /// Pins `tool` to the current selection (when `pin == true`), or unpins it so it follows
    /// future selection changes.
    pub fn set_tool_pin(&mut self, tool: ToolKind, pin: bool) {
        if pin {
            self.tool_pins.insert(tool, self.selected.clone());
        } else {
            self.tool_pins.remove(&tool);
        }
    }

    /// Whether `tool` currently keeps a pinned target set.
    #[must_use]
    pub fn is_tool_pinned(&self, tool: ToolKind) -> bool {
        self.tool_pins.contains_key(&tool)
    }

    /// Effective instance targets for `tool`: its pinned set when pinned, else the current
    /// selection.
    #[must_use]
    pub fn effective_targets(&self, tool: ToolKind) -> Vec<&TrackedInstance> {
        let ids = self.tool_pins.get(&tool).unwrap_or(&self.selected);
        ids.iter().filter_map(|id| self.instances.get(id)).collect()
    }

    /// Set of effective target instance ids for `tool`.
    #[must_use]
    pub fn effective_target_ids(&self, tool: ToolKind) -> BTreeSet<String> {
        self.effective_targets(tool)
            .into_iter()
            .map(|inst| inst.report.instance_id.clone())
            .collect()
    }

    /// Choices shown in the Profiler panel's source picker (driven by selection unless pinned).
    #[must_use]
    pub fn profiler_picker_choices(&self) -> Vec<&TrackedInstance> {
        self.effective_targets(ToolKind::Profiler)
    }

    /// Looks up a tracked instance by id.
    #[must_use]
    pub fn instance(&self, id: &str) -> Option<&TrackedInstance> {
        self.instances.get(id)
    }

    /// Looks up a session by id.
    #[must_use]
    pub fn session(&self, session_id: &str) -> Option<&SessionRecord> {
        self.sessions.get(session_id)
    }

    /// Returns all sessions belonging to `group`.
    #[must_use]
    pub fn sessions_in_group(&self, group: SessionGroup) -> Vec<&SessionRecord> {
        self.sessions.values().filter(|s| s.group == group).collect()
    }

    /// Total number of tracked (live + lost) instances.
    #[must_use]
    pub fn live_and_lost_count(&self) -> usize {
        self.instances.len()
    }

    /// Claims a shared device for `(user, host)` at `now_ms`.
    ///
    /// # Errors
    /// Refused with the current holder's name if another user already holds an active claim.
    pub fn claim_device(
        &mut self,
        device: &str,
        user: &str,
        host: &str,
        now_ms: u64,
    ) -> Result<DeviceClaim, String> {
        self.clock_ms = self.clock_ms.max(now_ms);
        if device.trim().is_empty() {
            return Err("device name must not be empty".into());
        }
        if let Some(existing) = self.device_claims.get(device) {
            let state = existing.state(user, now_ms, self.claim_lapse_ms);
            if state == DeviceClaimState::ClaimedByOther {
                return Err(format!(
                    "device `{device}` is claimed by {} on {}",
                    existing.user, existing.host
                ));
            }
        }
        let claim = DeviceClaim {
            device: device.to_owned(),
            host: host.to_owned(),
            user: user.to_owned(),
            claimed_at_ms: now_ms,
            last_heartbeat_ms: now_ms,
            released: false,
        };
        self.device_claims.insert(device.to_owned(), claim.clone());
        Ok(claim)
    }

    /// Refreshes every unreleased claim held by the local user. The pump calls this once a frame
    /// so a claim does not lapse while this editor stays open.
    pub fn heartbeat_own_claims(&mut self, now_ms: u64) {
        let user = self.local_user.clone();
        let host = self.local_host.clone();
        let mine: Vec<String> = self
            .device_claims
            .iter()
            .filter(|(_, claim)| !claim.released && claim.user == user)
            .map(|(device, _)| device.clone())
            .collect();
        for device in mine {
            self.heartbeat_device(&device, &user, &host, now_ms);
        }
    }

    /// Private or loopback sockets of tracked instances. The discovery pump sends its rate-limited
    /// ping only to these addresses.
    #[must_use]
    pub fn lan_peer_sockets(&self) -> Vec<SocketAddr> {
        let mut peers = Vec::new();
        for inst in self.instances.values() {
            if let Ok(addr) = parse_instance_socket_addr(&inst.report.address)
                && !peers.contains(&addr)
            {
                peers.push(addr);
            }
        }
        peers
    }

    /// Refreshes an active device claim's heartbeat timestamp.
    pub fn heartbeat_device(&mut self, device: &str, user: &str, host: &str, now_ms: u64) {
        self.clock_ms = self.clock_ms.max(now_ms);
        if let Some(claim) = self.device_claims.get_mut(device)
            && !claim.released
            && claim.user == user
        {
            claim.last_heartbeat_ms = now_ms;
            if !host.is_empty() {
                claim.host = host.to_owned();
            }
        }
    }

    /// Releases a shared device claim held by `user`.
    ///
    /// # Errors
    /// When the device is currently claimed by another user.
    pub fn release_device(&mut self, device: &str, user: &str, now_ms: u64) -> Result<(), String> {
        self.clock_ms = self.clock_ms.max(now_ms);
        if let Some(claim) = self.device_claims.get_mut(device) {
            let state = claim.state(user, now_ms, self.claim_lapse_ms);
            if state == DeviceClaimState::ClaimedByOther {
                return Err(format!(
                    "device `{device}` is claimed by {}, not {user}",
                    claim.user
                ));
            }
            claim.released = true;
            Ok(())
        } else {
            Err(format!("device `{device}` is not claimed"))
        }
    }

    /// Checks whether `user` is permitted to launch onto `device` at `now_ms`.
    ///
    /// # Errors
    /// Returns an error message naming the holding user when another user holds an active claim.
    pub fn check_device_launch_allowed(&self, device: &str, user: &str, now_ms: u64) -> Result<(), String> {
        if let Some(claim) = self.device_claims.get(device)
            && claim.state(user, now_ms, self.claim_lapse_ms) == DeviceClaimState::ClaimedByOther
        {
            return Err(format!(
                "device `{device}` is claimed by {} on {}; ask them to release it before launching",
                claim.user, claim.host
            ));
        }
        Ok(())
    }

    /// Current claim state of `device` relative to the local user.
    #[must_use]
    pub fn device_claim_state(&self, device: &str, now_ms: u64) -> DeviceClaimState {
        self.device_claims
            .get(device)
            .map_or(DeviceClaimState::Free, |c| {
                c.state(&self.local_user, now_ms, self.claim_lapse_ms)
            })
    }

    /// Most recent Tracy hand-off outcome.
    #[must_use]
    pub fn last_tracy_handoff(&self) -> Option<&TracyHandoffState> {
        self.last_tracy_handoff.as_ref()
    }

    /// Waits for the most recently spawned Tracy child process (deterministic test helper).
    pub fn wait_last_tracy_child(&mut self) {
        if let Some(mut child) = self.last_tracy_child.take() {
            let _ = child.wait();
        }
    }

    /// Spawns the configured Tracy Profiler GUI executable for `instance_id`.
    ///
    /// # Errors
    /// Missing instance, instance built without `tracy`, unset executable path, or OS spawn error.
    pub fn open_in_tracy(
        &mut self,
        instance_id: &str,
        tracy_path: &str,
    ) -> Result<(String, u16, Vec<String>), RpcError> {
        let inst = self.instances.get(instance_id).ok_or_else(|| {
            err(
                NOT_FOUND,
                codes::INSTANCE_NOT_FOUND,
                format!("No tracked instance named `{instance_id}`"),
            )
        })?;
        if !inst.report.tracy {
            self.last_tracy_handoff = Some(TracyHandoffState::Unavailable {
                reason: TRACY_MISSING_REASON.to_owned(),
            });
            return Err(err(
                INVALID_PARAMS,
                codes::TRACY_NOT_ENABLED,
                TRACY_MISSING_REASON,
            ));
        }
        let exe = tracy_path.trim();
        if exe.is_empty() {
            let reason = format!(
                "Tracy profiler executable path is not set (configure `{TRACY_PATH_PREF}`; see {TRACY_INSTALL_DOC} for Tracy v{TRACY_GUI_VERSION})"
            );
            self.last_tracy_handoff = Some(TracyHandoffState::Unavailable {
                reason: reason.clone(),
            });
            return Err(err(INVALID_PARAMS, codes::TRACY_PATH_UNSET, reason));
        }
        let host = extract_host(&inst.report.address);
        let port = inst.report.tracy_port.unwrap_or(DEFAULT_TRACY_PORT);
        let port_str = port.to_string();
        let command = vec![
            exe.to_owned(),
            "-a".to_owned(),
            host.clone(),
            "-p".to_owned(),
            port_str.clone(),
        ];
        match Command::new(exe)
            .args(["-a", &host, "-p", &port_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.last_tracy_child = Some(child);
                self.last_tracy_handoff = Some(TracyHandoffState::Spawned {
                    command: command.clone(),
                });
                Ok((host, port, command))
            }
            Err(io_err) => {
                let err_text = io_err.to_string();
                self.last_tracy_handoff = Some(TracyHandoffState::SpawnFailed {
                    command: command.clone(),
                    error: err_text.clone(),
                });
                Err(RpcError {
                    code: INVALID_PARAMS,
                    message: format!("failed to spawn `{}`: {err_text}", command.join(" ")),
                    data: Some(json!({
                        "code": codes::TRACY_SPAWN_FAILED,
                        "command": command,
                        "hint": "check profiling.tracy_path in Editor Preferences",
                    })),
                })
            }
        }
    }

    /// Serializes the full session browser state for `editor.sessions`.
    #[must_use]
    pub fn to_json(&self, tracy_path_configured: bool) -> Value {
        let now = self.clock_ms;
        let group_json = |group: SessionGroup| -> Vec<Value> {
            self.sessions_in_group(group)
                .into_iter()
                .map(|s| {
                    let members: Vec<Value> = s
                        .instance_ids
                        .iter()
                        .filter_map(|id| self.instances.get(id))
                        .map(|inst| {
                            json!({
                                "instance_id": inst.report.instance_id,
                                "state": inst.state.as_str(),
                                "error": inst.error,
                                "tracy_ready": inst.report.tracy,
                                "tracy_unavailable_reason": (!inst.report.tracy).then_some(TRACY_MISSING_REASON),
                                "report": inst.report.to_public_json(),
                            })
                        })
                        .collect();
                    json!({
                        "session_id": s.session_id,
                        "label": s.label,
                        "group": s.group.as_str(),
                        "host_user": s.host_user,
                        "device_name": s.device_name,
                        "state": s.state.as_str(),
                        "instances": members,
                    })
                })
                .collect()
        };
        let claims: Vec<Value> = self
            .device_claims
            .values()
            .map(|c| {
                json!({
                    "device": c.device,
                    "host": c.host,
                    "user": c.user,
                    "state": c.state(&self.local_user, now, self.claim_lapse_ms).as_str(),
                })
            })
            .collect();
        let pins: BTreeMap<&'static str, Vec<String>> = self
            .tool_pins
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        json!({
            "discovery": self.discovery_enabled,
            "local_user": self.local_user,
            "local_host": self.local_host,
            "tracy_gui_version": TRACY_GUI_VERSION,
            "tracy_path_configured": tracy_path_configured,
            "selected": self.selected,
            "pins": pins,
            "groups": {
                "this_editor": group_json(SessionGroup::ThisEditor),
                "my_other_launches": group_json(SessionGroup::MyOtherLaunches),
                "other_users": group_json(SessionGroup::OtherUsers),
                "standalone": group_json(SessionGroup::Standalone),
            },
            "device_claims": claims,
        })
    }
}

fn extract_host(address: &str) -> String {
    let stripped = address
        .trim()
        .strip_prefix("ws://")
        .unwrap_or(address.trim())
        .trim_end_matches('/');
    if let Ok(sock) = stripped.parse::<SocketAddr>() {
        return sock.ip().to_string();
    }
    stripped
        .split(':')
        .next()
        .filter(|h| !h.is_empty())
        .unwrap_or("127.0.0.1")
        .to_owned()
}

/// The Tracy executable path stored in editor preferences. Empty when the preference is unset.
pub(crate) fn tracy_path_from_world(world: &World) -> String {
    world
        .get_resource::<EditorPreferences>()
        .map(|prefs| prefs.text(TRACY_PATH_PREF))
        .unwrap_or_default()
}

fn sync_discovery_pref_from_world(world: &mut World) {
    let pref_on = world
        .get_resource::<EditorPreferences>()
        .map(|prefs| prefs.bool(LAN_DISCOVERY_PREF));
    if let Some(on) = pref_on {
        world
            .get_resource_or_insert_with(RemoteSessions::default)
            .set_discovery_enabled(on);
    }
}

/// Connects the editor's ProfilerView to the first unpinned Profiler target instance when it has
/// a reachable agent endpoint.
pub(crate) fn sync_profiler_source_for_selection(world: &mut World) -> Option<String> {
    let target = {
        let sessions = world.get_resource::<RemoteSessions>()?;
        if sessions.is_tool_pinned(ToolKind::Profiler) {
            return None;
        }
        sessions
            .profiler_picker_choices()
            .into_iter()
            .find(|inst| inst.state == InstanceState::Live && inst.error.is_none())
            .map(|inst| {
                (
                    inst.report.origin,
                    inst.report.address.clone(),
                    inst.report.token.clone(),
                )
            })
    }?;
    let (origin, address, token) = target;
    if origin == InstanceOrigin::InEditorPlay {
        return crate::profiler_source::set_source(world, crate::profiler_source::ProfilerSource::Pie)
            .err()
            .map(|(_, msg)| msg);
    }
    let token = token?;
    if let Ok(sock) = parse_instance_socket_addr(&address) {
        return crate::profiler_source::set_lan_remote_source(world, sock, token)
            .err()
            .map(|(_, msg)| msg);
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Agent protocol handlers (`book/agents/remote-profiling.md`)

fn editor_sessions(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    sync_discovery_pref_from_world(world);
    let tracy_configured = !tracy_path_from_world(world).trim().is_empty();
    let sessions = world.get_resource_or_insert_with(RemoteSessions::default);
    Ok(sessions.to_json(tracy_configured))
}

fn editor_session_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let ids = match params.get("instances") {
        Some(Value::Array(items)) => {
            let mut parsed = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    err(
                        INVALID_PARAMS,
                        codes::BAD_PARAM,
                        "`instances` must be an array of instance id strings",
                    )
                })?;
                parsed.push(s.to_owned());
            }
            Some(parsed)
        }
        None | Some(Value::Null) => None,
        Some(_) => {
            return Err(err(
                INVALID_PARAMS,
                codes::BAD_PARAM,
                "`instances` must be an array of instance id strings",
            ));
        }
    };
    let tool = match params.get("tool") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => Some(ToolKind::parse(raw).ok_or_else(|| {
            err(
                INVALID_PARAMS,
                codes::BAD_PARAM,
                format!("unknown tool `{raw}`; expected profiler, log, console, or tests"),
            )
        })?),
        Some(_) => {
            return Err(err(INVALID_PARAMS, codes::BAD_PARAM, "`tool` must be a string"));
        }
    };
    let pin = match params.get("pin") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(err(INVALID_PARAMS, codes::BAD_PARAM, "`pin` must be a boolean"));
        }
    };
    if pin.is_some() && tool.is_none() {
        return Err(err(
            INVALID_PARAMS,
            codes::BAD_PARAM,
            "`tool` is required when `pin` is specified",
        ));
    }

    {
        let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
        if let Some(ids) = &ids {
            sessions
                .select_instances(ids)
                .map_err(|msg| err(NOT_FOUND, codes::INSTANCE_NOT_FOUND, msg))?;
        }
        if let (Some(tool), Some(pin)) = (tool, pin) {
            sessions.set_tool_pin(tool, pin);
        }
    }

    let profiler_error = if ids.is_some() {
        sync_profiler_source_for_selection(world)
    } else {
        None
    };

    let sessions = world.resource::<RemoteSessions>();
    let picker: Vec<&str> = sessions
        .profiler_picker_choices()
        .into_iter()
        .map(|i| i.report.instance_id.as_str())
        .collect();
    Ok(json!({
        "selected": sessions.selected_ids(),
        "profiler_choices": picker,
        "profiler_error": profiler_error,
    }))
}

fn editor_session_add(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let address = params.get("address").and_then(Value::as_str).ok_or_else(|| {
        err(
            INVALID_PARAMS,
            codes::BAD_PARAM,
            "`address` (host:port) is required",
        )
    })?;
    let token = match params.get("token") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::String(_)) => None,
        Some(_) => {
            return Err(err(INVALID_PARAMS, codes::BAD_PARAM, "`token` must be a string"));
        }
    };
    let name = match params.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(err(INVALID_PARAMS, codes::BAD_PARAM, "`name` must be a string"));
        }
    };
    let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
    let now = sessions.clock_ms;
    let added = sessions.add_manual_address(address, token, name, now);
    Ok(json!({
        "instance_id": added.report.instance_id,
        "address": added.report.address,
        "state": added.state.as_str(),
        "error": added.error,
        "report": added.report.to_public_json(),
    }))
}

fn editor_discovery(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let on = params
        .get("on")
        .and_then(Value::as_bool)
        .ok_or_else(|| err(INVALID_PARAMS, codes::BAD_PARAM, "`on` (boolean) is required"))?;
    let _ = world
        .get_resource_or_insert_with(EditorPreferences::default)
        .set(LAN_DISCOVERY_PREF, &PrefValue::Bool(on));
    world
        .get_resource_or_insert_with(RemoteSessions::default)
        .set_discovery_enabled(on);
    Ok(json!({ "on": on }))
}

fn editor_tracy_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance_id = params
        .get("instance")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            err(
                INVALID_PARAMS,
                codes::BAD_PARAM,
                "`instance` (instance id string) is required",
            )
        })?;
    let tracy_path = tracy_path_from_world(world);
    let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
    let (host, port, command) = sessions.open_in_tracy(instance_id, &tracy_path)?;
    Ok(json!({
        "ok": true,
        "instance": instance_id,
        "host": host,
        "port": port,
        "command": command,
        "tracy_gui_version": TRACY_GUI_VERSION,
    }))
}

fn editor_device_claim(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let device = params
        .get("device")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            err(
                INVALID_PARAMS,
                codes::BAD_PARAM,
                "`device` (non-empty device name or serial) is required",
            )
        })?;
    let action = params.get("action").and_then(Value::as_str).ok_or_else(|| {
        err(
            INVALID_PARAMS,
            codes::DEVICE_BAD_ACTION,
            "`action` must be \"claim\" or \"release\"",
        )
    })?;
    let user_override = match params.get("user") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => {
            return Err(err(
                INVALID_PARAMS,
                codes::BAD_PARAM,
                "`user` must be a non-empty string",
            ));
        }
    };
    let host_override = match params.get("host") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => {
            return Err(err(
                INVALID_PARAMS,
                codes::BAD_PARAM,
                "`host` must be a non-empty string",
            ));
        }
    };

    let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
    let user = user_override.unwrap_or_else(|| sessions.local_user.clone());
    let host = host_override.unwrap_or_else(|| sessions.local_host.clone());
    let now = sessions.clock_ms;
    match action {
        "claim" => {
            let claim = sessions
                .claim_device(device, &user, &host, now)
                .map_err(|msg| err(INVALID_PARAMS, codes::DEVICE_ALREADY_CLAIMED, msg))?;
            Ok(json!({
                "device": claim.device,
                "claimed_by": claim.user,
                "host": claim.host,
                "state": sessions.device_claim_state(device, now).as_str(),
            }))
        }
        "release" => {
            sessions
                .release_device(device, &user, now)
                .map_err(|msg| err(INVALID_PARAMS, codes::DEVICE_NOT_CLAIMED, msg))?;
            Ok(json!({
                "device": device,
                "state": sessions.device_claim_state(device, now).as_str(),
            }))
        }
        _ => Err(err(
            INVALID_PARAMS,
            codes::DEVICE_BAD_ACTION,
            format!("unknown action `{action}`; expected \"claim\" or \"release\""),
        )),
    }
}

/// Agent protocol methods registered by [`RemoteSessions`] (`book/agents/remote-profiling.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.sessions",
                tool: "sessions",
                description: "List active and ended profiling sessions grouped into this_editor, \
                    my_other_launches, other_users, and standalone, together with tracked instance \
                    reports, selection, tool pins, shared device claims, and Tracy configuration.",
                params: &[],
                result: "{ discovery, local_user, local_host, tracy_gui_version, tracy_path_configured, selected, pins, groups, device_claims }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_sessions as Handler,
        ),
        (
            MethodSchema {
                name: "editor.session_select",
                tool: "session_select",
                description: "Select a subset of tracked instances to drive unpinned editor tools \
                    (Profiler, Output Log, Console, Tests), or pin/unpin a specific tool. Errors: \
                    session_bad_param, session_instance_not_found.",
                params: &[
                    ParamSchema {
                        name: "instances",
                        kind: "array",
                        required: false,
                        description: "Array of tracked instance id strings to select.",
                    },
                    ParamSchema {
                        name: "tool",
                        kind: "string",
                        required: false,
                        description: "Tool to pin or unpin: profiler, log, console, or tests.",
                    },
                    ParamSchema {
                        name: "pin",
                        kind: "boolean",
                        required: false,
                        description: "Pin (true) or unpin (false) `tool` to the current selection.",
                    },
                ],
                result: "{ selected, profiler_choices, profiler_error }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_session_select as Handler,
        ),
        (
            MethodSchema {
                name: "editor.session_add",
                tool: "session_add",
                description: "Manually add a remote or local game instance by host:port. Invalid \
                    or non-LAN entries stay listed with their error. Errors: session_bad_param.",
                params: &[
                    ParamSchema {
                        name: "address",
                        kind: "string",
                        required: true,
                        description: "Private LAN or loopback host:port (or ws://host:port).",
                    },
                    ParamSchema {
                        name: "token",
                        kind: "string",
                        required: false,
                        description: "Optional agent bearer token for direct profiler polling.",
                    },
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "Optional display name for the manual entry.",
                    },
                ],
                result: "{ instance_id, address, state, error, report }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_session_add as Handler,
        ),
        (
            MethodSchema {
                name: "editor.discovery",
                tool: "discovery",
                description: "Enable or disable opt-in LAN instance discovery (off by default, \
                    never active on public networks). Errors: session_bad_param.",
                params: &[ParamSchema {
                    name: "on",
                    kind: "boolean",
                    required: true,
                    description: "True to enable LAN discovery pings and replies, false to disable.",
                }],
                result: "{ on }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_discovery as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tracy_open",
                tool: "tracy_open",
                description: "Spawn the configured Tracy Profiler GUI executable (v0.14.1) aimed \
                    at a Tracy-enabled instance's host and listen port. Errors: session_bad_param, \
                    session_instance_not_found, tracy_not_enabled, tracy_path_unset, tracy_spawn_failed.",
                params: &[ParamSchema {
                    name: "instance",
                    kind: "string",
                    required: true,
                    description: "Tracked instance id to open in Tracy.",
                }],
                result: "{ ok, instance, host, port, command, tracy_gui_version }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_tracy_open as Handler,
        ),
        (
            MethodSchema {
                name: "editor.device_claim",
                tool: "device_claim",
                description: "Claim or release an advisory shared-device lock for team launch \
                    coordination (claims lapse after 10 minutes without a heartbeat). Errors: \
                    session_bad_param, device_bad_action, device_already_claimed, device_not_claimed.",
                params: &[
                    ParamSchema {
                        name: "device",
                        kind: "string",
                        required: true,
                        description: "Target device serial or hostname.",
                    },
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "\"claim\" or \"release\".",
                    },
                    ParamSchema {
                        name: "user",
                        kind: "string",
                        required: false,
                        description: "Optional user name override (defaults to local OS user).",
                    },
                    ParamSchema {
                        name: "host",
                        kind: "string",
                        required: false,
                        description: "Optional host name override (defaults to local hostname).",
                    },
                ],
                result: "{ device, claimed_by?, host?, state }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_device_claim as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn discovery_wire_roundtrip_strips_token_and_rejects_bad_versions() {
        let mut rep = InstanceReport {
            instance_id: "i1".into(),
            session_id: "s1".into(),
            name: "Game".into(),
            project_name: "demo".into(),
            build_kind: BuildKind::Dev,
            platform: "linux".into(),
            device_name: "box".into(),
            host_user: "alice".into(),
            level: "main".into(),
            uptime_ms: 42,
            tracy: true,
            tracy_port: Some(8086),
            address: "ws://192.168.1.20:4100".into(),
            token: Some("secret-bearer".into()),
            origin: InstanceOrigin::Discovered,
        };
        let msg = DiscoveryMessage::reply(rep.clone());
        let bytes = msg.encode().expect("encode");
        let text = std::str::from_utf8(&bytes).expect("utf8");
        assert!(!text.contains("secret-bearer"), "token must never hit wire");
        let decoded = DiscoveryMessage::decode(&bytes).expect("decode");
        rep.token = None;
        assert_eq!(decoded, DiscoveryMessage::reply(rep));

        let bad_ver = br#"{"kind":"ping","version":99,"sender_user":"a","sender_host":"h","project":"p"}"#;
        assert!(DiscoveryMessage::decode(bad_ver).is_err());
    }

    #[test]
    fn lan_ip_filter_allows_private_and_blocks_public() {
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 1, 2))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9))));
        assert!(is_lan_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_lan_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_lan_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
    }

    #[test]
    fn discovery_socket_loopback_roundtrip_and_public_refusal() {
        let a = DiscoverySocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).expect("bind a");
        let b = DiscoverySocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).expect("bind b");
        let b_addr = b.local_addr().expect("b addr");

        let ping = DiscoveryMessage::Ping {
            version: DISCOVERY_PROTOCOL_VERSION,
            sender_user: "alice".into(),
            sender_host: "devbox".into(),
            project: "demo".into(),
        };
        // Public IP send must be refused.
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 4200);
        assert!(a.send(&ping, public).is_err());

        // Loopback send succeeds.
        a.send(&ping, b_addr).expect("send loopback");
        let mut received = None;
        for _ in 0..100 {
            if let Some((msg, _from)) = b.try_recv().expect("recv") {
                received = Some(msg);
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(received, Some(ping));
    }

    #[test]
    fn session_groups_classify_all_four_buckets() {
        let mut s = RemoteSessions::with_identity("alice", "box-a");
        s.register_local_session("local-s", "My Launch");
        let mk = |id: &str, sid: &str, user: &str, dev: &str, origin: InstanceOrigin| InstanceReport {
            instance_id: id.into(),
            session_id: sid.into(),
            name: id.into(),
            project_name: "p".into(),
            build_kind: BuildKind::Dev,
            platform: "linux".into(),
            device_name: dev.into(),
            host_user: user.into(),
            level: String::new(),
            uptime_ms: 10,
            tracy: false,
            tracy_port: None,
            address: "ws://192.168.1.10:4100".into(),
            token: None,
            origin,
        };
        s.record_instance(
            mk("i1", "local-s", "alice", "box-a", InstanceOrigin::Launched),
            10,
        );
        s.record_instance(
            mk(
                "i2",
                "other-machine-s",
                "alice",
                "box-b",
                InstanceOrigin::Discovered,
            ),
            10,
        );
        s.record_instance(mk("i3", "bob-s", "bob", "box-c", InstanceOrigin::Discovered), 10);
        s.record_instance(mk("i4", "i4", "bob", "box-d", InstanceOrigin::Discovered), 10);

        assert_eq!(s.sessions_in_group(SessionGroup::ThisEditor).len(), 1);
        assert_eq!(s.sessions_in_group(SessionGroup::MyOtherLaunches).len(), 1);
        assert_eq!(s.sessions_in_group(SessionGroup::OtherUsers).len(), 1);
        assert_eq!(s.sessions_in_group(SessionGroup::Standalone).len(), 1);
    }
}
