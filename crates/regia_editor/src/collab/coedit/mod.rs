// SPDX-License-Identifier: MPL-2.0
//! Live co-editing: the edit channel's frames, session rules and host pipeline
//! (`docs/specs/127-live-co-editing.md` § 3, § 4, § 6; ADR-10314).
//!
//! The core is sans-IO: [`host::EditHost`] and [`client::EditClient`] take received bytes and a
//! pump step, and hand back bytes to send. The same code runs over the nonblocking TCP edit
//! channel and over the in-process loopback harness the tests use (no sockets, no clock). Commands
//! reach the edit world only through the [`EditWorld`] seam; [`ecs::EcsEditWorld`] is the editor's.
//!
//! Extension seams: leases sit behind [`host::LeaseSeam`] (the default stub always acquires until
//! entity leases are enabled), frame bodies travel in plaintext until Noise record framing wraps
//! them (the frame budget already reserves the record overhead), scopes grant `observe` and `edit`
//! until per-participant scope tables are added, and asset frames are refused until asset
//! replication is enabled.

pub mod client;
pub mod ecs;
pub mod frame;
pub mod gesture;
pub mod host;
pub mod link;
pub mod package;
pub mod route;
pub mod session;

use std::net::{IpAddr, SocketAddr};

use regia_core::id::Guid;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use frame::EditCommand;

/// Pump steps per second: the session pump runs with the presence tick (100 ms).
pub const STEPS_PER_SECOND: u64 = 10;
/// Steps without anything sent before a `keepalive` goes out (§ 4.3: 5 s).
pub const KEEPALIVE_STEPS: u64 = 5 * STEPS_PER_SECOND;
/// Steps of silence that close a channel (§ 4.3: 15 s).
pub const SILENCE_STEPS: u64 = 15 * STEPS_PER_SECOND;
/// Requests a host applies per channel per pump step (§ 4.3).
pub const REQUESTS_PER_STEP: usize = 32;
/// Frames of any kind a pump step reads per channel.
pub const FRAMES_PER_STEP: usize = 256;
/// Bytes a channel may have queued to send before it is closed as a slow consumer (§ 4.3: 8 MiB).
pub const SEND_BUFFER: usize = 8 << 20;
/// Commits the replay buffer keeps (§ 6.6).
pub const REPLAY_COMMITS: usize = 4_096;
/// Encoded bytes the replay buffer keeps (§ 6.6: 32 MiB).
pub const REPLAY_BYTES: usize = 32 << 20;
/// Request-id cache entries per participant (§ 6.2).
pub const DEDUP_ENTRIES: usize = 4_096;
/// Session-log rows kept in memory for `editor.collab_log` (the replay buffer's length).
pub const LOG_ROWS: usize = REPLAY_COMMITS;

/// Refusal: the `hello` nonce is not a currently accepted participant bound to this endpoint.
pub const UNKNOWN_PARTICIPANT: &str = "collab_unknown_participant";
/// Refusal: a request names a participant other than the channel's binding.
pub const PARTICIPANT_MISMATCH: &str = "collab_participant_mismatch";
/// Refusal: the request's epoch is not the session's.
pub const STALE_EPOCH: &str = "collab_stale_epoch";
/// Refusal: a `base` revision is not the host's current one.
pub const STALE_REVISION: &str = "collab_stale_revision";
/// Refusal: a target entity does not exist.
pub const TARGET_GONE: &str = "collab_target_gone";
/// Refusal: more than 256 affected GUIDs.
pub const TOO_MANY_TARGETS: &str = "collab_too_many_targets";
/// Refusal: the request names another document.
pub const CROSS_DOCUMENT: &str = "collab_cross_document";
/// Refusal: the method is outside the participant's scope.
pub const SCOPE: &str = "collab_scope";
/// Refusal: the channel's peer stopped reading and its send buffer filled.
pub const SLOW_CONSUMER: &str = "collab_slow_consumer";
/// Refusal: the joiner could not reach the host's edit channel.
pub const NO_EDIT_CHANNEL: &str = "collab_no_edit_channel";
/// Closure: nothing heard for [`SILENCE_STEPS`] (the presence page's code).
pub const TIMEOUT: &str = "collab_timeout";
/// Closure: the host ended the session (the presence page's code).
pub const HOST_LEFT: &str = "collab_host_left";

/// A refused request or frame: a code from the spec 127 § 7.7 catalogue, a message and the data
/// the client needs to recover.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    /// Lowercase protocol code.
    pub code: &'static str,
    /// Human-readable detail.
    pub message: String,
    /// Recovery data (current revisions, ...), `null` when there is none.
    pub data: Value,
}

impl Refusal {
    /// A refusal without recovery data.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: Value::Null,
        }
    }

    /// A refusal carrying recovery data.
    #[must_use]
    pub fn with_data(code: &'static str, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data,
        }
    }
}

/// Who an applied command is attributed to on an undo stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Author {
    /// Participant id.
    pub id: u64,
    /// Display label (`"Ana (participant 3)"`).
    pub label: String,
    /// Whether the author is someone other than this machine's participant: remote entries are
    /// labeled in the Undo History panel.
    pub remote: bool,
}

/// The edit world a session applies commands to. Implementations validate a command completely
/// before mutating anything: a refused command leaves the world untouched (§ 6.3, no partial
/// commit).
pub trait EditWorld {
    /// Whether an entity with `guid` exists.
    fn exists(&mut self, guid: Guid) -> bool;
    /// Validates `command` and applies it as one undo entry attributed to `author`.
    ///
    /// # Errors
    /// [`TARGET_GONE`] or `collab_schema_mismatch`; the world is unchanged.
    fn apply(&mut self, command: &EditCommand, author: &Author) -> Result<(), Refusal>;
    /// The world's level state as JSON, for a snapshot resync.
    ///
    /// # Errors
    /// When the world cannot be serialized.
    fn snapshot(&mut self) -> Result<Value, Refusal>;
    /// Replaces the world's level state with a snapshot, updates the open level identity from
    /// `document`, and clears the undo stack (§ 6.6).
    ///
    /// # Errors
    /// When the snapshot does not load; the world may then be empty and the client resyncs.
    fn restore(&mut self, scene: &Value, document: &frame::Document) -> Result<(), Refusal>;
    /// A digest of the level state: equal digests mean converged worlds.
    fn digest(&mut self) -> String;
}

/// A presence admission row (`specs/19`, ADR-7842): the table the edit channel's `hello` is
/// checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionRow {
    /// The endpoint the presence join came from.
    pub endpoint: SocketAddr,
    /// Where the join stands.
    pub state: AdmissionState,
    /// The participant id the host assigned.
    pub participant: u64,
}

/// A presence join's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionState {
    /// Waiting for the host's decision.
    Pending,
    /// Accepted: the only state the edit channel admits.
    Accepted,
    /// Rejected by the host.
    Rejected,
}

/// Lookup into the presence admission table. A nonce that expired is simply absent.
pub trait Admissions {
    /// The row for a join nonce.
    fn lookup(&self, nonce: Guid) -> Option<AdmissionRow>;
}

/// An admission table held as a list of `(nonce, row)` pairs (tests and small sessions).
#[derive(Clone, Debug, Default)]
pub struct AdmissionList(pub Vec<(Guid, AdmissionRow)>);

impl Admissions for AdmissionList {
    fn lookup(&self, nonce: Guid) -> Option<AdmissionRow> {
        self.0.iter().find(|(n, _)| *n == nonce).map(|(_, row)| *row)
    }
}

/// Whether a channel's peer is the endpoint a presence join was accepted from. Presence is UDP and
/// the edit channel TCP, so their source ports differ: the host part must match (IPv4-mapped IPv6
/// compared as IPv4).
#[must_use]
pub fn same_endpoint(channel_peer: SocketAddr, accepted: SocketAddr) -> bool {
    canonical(channel_peer.ip()) == canonical(accepted.ip())
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

/// The editor's live co-editing state: present while a session has an edit channel. The
/// presence status (`editor.collab_participants`) reads it; reads never pump the channel.
#[derive(Resource)]
pub enum CoeditSession {
    /// This editor hosts the session (the committer).
    Host {
        /// The host core.
        host: host::EditHost,
        /// The edit channel's listening address.
        address: SocketAddr,
    },
    /// This editor is a participant.
    Client {
        /// The participant core.
        client: client::EditClient,
        /// The host's edit-channel address.
        address: SocketAddr,
    },
}

impl CoeditSession {
    /// The § 3 / § 12 fields `editor.collab_participants` adds: `edit_channel`, `epoch`,
    /// `sequence`, `syncing` and `observers` (accepted ids in `accepted` without an open edit
    /// channel; the host's view, empty on a participant).
    #[must_use]
    pub fn status(&self, accepted: &[u64]) -> Value {
        match self {
            Self::Host { host, address } => {
                let open = host.edit_channels();
                let observers: Vec<u64> = accepted.iter().copied().filter(|id| !open.contains(id)).collect();
                json!({ "edit_channel": address.to_string(), "epoch": host.epoch(), "sequence": host.sequence(),
                    "syncing": false, "observers": observers })
            }
            Self::Client { client, address } => {
                let epoch =
                    (client.participant().is_some() && client.closed().is_none()).then(|| client.epoch());
                json!({ "edit_channel": address.to_string(), "epoch": epoch, "sequence": client.sequence(),
                    "syncing": client.syncing() && client.closed().is_none(), "observers": [] })
            }
        }
    }

    /// Whether local edit calls are packaged as requests: a host that has not ended, or a
    /// participant whose channel is open.
    #[must_use]
    pub fn live(&self) -> bool {
        match self {
            Self::Host { host, .. } => !host.ended(),
            Self::Client { client, .. } => client.closed().is_none(),
        }
    }

    /// The fields when no edit channel exists.
    #[must_use]
    pub fn off_status() -> Value {
        json!({ "edit_channel": null, "epoch": null, "sequence": 0, "syncing": false, "observers": [] })
    }
}

#[cfg(test)]
mod tests;
