// SPDX-License-Identifier: MPL-2.0
//! The edit-channel frame format, version 1 (`docs/specs/127-live-co-editing.md` § 4.1-4.2).
//!
//! On the wire a frame is a `u32` big-endian body length followed by the body. The body is one
//! JSON object with a `v` field (`1`) and a `kind` field naming one of the § 4.2 frame kinds; every
//! object in it refuses unknown fields. This is a network frame, not a project file: nothing here
//! is written under the project and it is not a spec 12 § 4a content format (spec 127 § 11).
//!
//! Budget (§ 4.1): a whole frame, length prefix included, is at most [`MAX_FRAME`] bytes. The
//! plaintext body is capped at [`MAX_PLAINTEXT`], which leaves [`RECORD_OVERHEAD`] bytes for the
//! Noise record tag and counter, so turning encryption on does not move the budget.

use std::collections::BTreeMap;

use regia_core::id::Guid;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The frame body version this build writes and the only one it reads.
pub const FRAME_VERSION: u64 = 1;
/// Largest frame on the wire, length prefix and record overhead included (§ 4.1): 1 MiB.
pub const MAX_FRAME: usize = 1 << 20;
/// Bytes of the big-endian `u32` length prefix.
pub const LENGTH_PREFIX: usize = 4;
/// Bytes reserved per frame for the Noise record: a 16-byte AEAD tag and an 8-byte counter (§ 8.2).
pub const RECORD_OVERHEAD: usize = 24;
/// Largest body length a reader accepts in a length prefix.
pub const MAX_BODY: usize = MAX_FRAME - LENGTH_PREFIX;
/// Largest plaintext JSON body an encoder produces.
pub const MAX_PLAINTEXT: usize = MAX_BODY - RECORD_OVERHEAD;
/// Payload bytes of one asset chunk (§ 9.2); base64 makes it 699,052 characters.
pub const ASSET_CHUNK_PAYLOAD: usize = 512 * 1024;
/// Most entity GUIDs one request may name in `affected` (§ 6.2).
pub const MAX_AFFECTED: usize = 256;
/// Longest project id, level id, method, component or path string a frame carries.
pub const MAX_TEXT: usize = 256;

/// Refusal code: a length prefix above [`MAX_BODY`], or a stream that ends inside a frame.
pub const FRAME_TOO_LARGE: &str = "collab_frame_too_large";
/// Refusal code: a body that is not a version-1 frame (bad JSON, unknown kind or field, wrong `v`).
pub const SCHEMA_MISMATCH: &str = "collab_schema_mismatch";

/// A refused frame. Both codes close the channel.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {detail}")]
pub struct FrameError {
    /// Lowercase protocol code ([`FRAME_TOO_LARGE`] or [`SCHEMA_MISMATCH`]).
    pub code: &'static str,
    /// What was wrong, for logs.
    pub detail: String,
}

impl FrameError {
    fn too_large(detail: impl Into<String>) -> Self {
        Self {
            code: FRAME_TOO_LARGE,
            detail: detail.into(),
        }
    }

    fn schema(detail: impl Into<String>) -> Self {
        Self {
            code: SCHEMA_MISMATCH,
            detail: detail.into(),
        }
    }
}

/// A random 128-bit request id in its wire form: exactly 32 lowercase hex digits (§ 6.2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RequestId(String);

impl RequestId {
    /// The id for a raw 128-bit value.
    #[must_use]
    pub fn from_u128(value: u128) -> Self {
        Self(format!("{value:032x}"))
    }

    /// A fresh random id.
    #[must_use]
    pub fn new_random() -> Self {
        Self::from_u128(Guid::new_random().as_u128())
    }

    /// The 32 hex digits.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RequestId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(Self(value))
        } else {
            Err("request_id must be 32 lowercase hex digits".into())
        }
    }
}

impl From<RequestId> for String {
    fn from(value: RequestId) -> Self {
        value.0
    }
}

/// A session capability (§ 5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Presence plus commits, the session log and asset manifests.
    Observe,
    /// Submitting edit requests (implies `observe`).
    Edit,
    /// Pulling assets and their `.meta`.
    AssetsRead,
    /// Pushing assets and their `.meta` under a claim.
    AssetsWrite,
}

impl Capability {
    /// The wire name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Edit => "edit",
            Self::AssetsRead => "assets_read",
            Self::AssetsWrite => "assets_write",
        }
    }
}

/// The one document a request edits (§ 6.2): a project and a level in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    /// Project id.
    pub project: String,
    /// Level id.
    pub level: String,
}

/// The level a commit applied to (§ 6.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitDocument {
    /// Level id.
    pub level: String,
}

/// The revisions a request was built against (§ 7.3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Base {
    /// The level revision.
    pub level: u64,
    /// Per-entity revisions; an entity the participant has never seen a commit for is `0`.
    pub entities: BTreeMap<Guid, u64>,
}

/// One edit request (§ 6.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestFrame {
    /// The session epoch the participant believes is current.
    pub epoch: u64,
    /// The participant-minted idempotency key.
    pub request_id: RequestId,
    /// Must equal the id the channel's `hello` bound (§ 4.2).
    pub participant: u64,
    /// The one document the request edits.
    pub document: Document,
    /// Revisions the edit was built against.
    pub base: Base,
    /// Every entity GUID the edit touches, at most [`MAX_AFFECTED`].
    pub affected: Vec<Guid>,
    /// The edit method (`editor.set_property`, `editor.spawn`, ...).
    pub method: String,
    /// The method's parameters, entities named by GUID.
    pub params: Value,
}

/// A GUID-addressed committed command (§ 6.5 `command`): what every participant applies.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditCommand {
    /// Restore serialized subtrees, or apply a host-planned duplicate with assigned identities.
    Subtrees {
        /// The captured scene records, using the scene crate's existing RON format.
        scene: String,
        /// Root GUIDs to remove when compensating this commit.
        roots: Vec<Guid>,
        /// All GUIDs created by the serialized subtrees.
        created: Vec<Guid>,
        /// External parents to reattach after the scene records have spawned.
        parents: BTreeMap<Guid, Guid>,
        /// Source-to-copy identities for a duplicate; empty for a restore.
        copies: BTreeMap<Guid, Guid>,
    },
    /// Create one entity with a host-assigned GUID.
    Spawn {
        /// The new entity's GUID.
        guid: Guid,
        /// Display name.
        name: String,
        /// Parent entity, if any.
        parent: Option<Guid>,
        /// Initial translation.
        translation: [f32; 3],
    },
    /// Set one reflected field (`path` empty = the whole component).
    SetProperty {
        /// Target entity.
        guid: Guid,
        /// Component short type name.
        component: String,
        /// Reflected field path.
        path: String,
        /// The new value in the reflection JSON form.
        value: Value,
    },
    /// Delete entity subtrees.
    Delete {
        /// Roots to delete.
        guids: Vec<Guid>,
    },
    /// Move an entity under another (or to the root).
    Reparent {
        /// The child.
        guid: Guid,
        /// The new parent; `None` = root.
        parent: Option<Guid>,
    },
    /// Add a reflected component.
    AddComponent {
        /// Target entity.
        guid: Guid,
        /// Component short type name.
        component: String,
        /// The value; `None` = the reflected default.
        value: Option<Value>,
    },
    /// Remove a component.
    RemoveComponent {
        /// Target entity.
        guid: Guid,
        /// Component short type name.
        component: String,
    },
}

impl EditCommand {
    /// The GUIDs the command touches (what `affected` must cover).
    #[must_use]
    pub fn touched(&self) -> Vec<Guid> {
        let mut out = match self {
            Self::Subtrees { parents, copies, .. } => {
                parents.values().chain(copies.keys()).copied().collect()
            }
            Self::Spawn { parent, .. } => parent.iter().copied().collect(),
            Self::SetProperty { guid, .. }
            | Self::AddComponent { guid, .. }
            | Self::RemoveComponent { guid, .. } => vec![*guid],
            Self::Delete { guids } => guids.clone(),
            Self::Reparent { guid, parent } => std::iter::once(*guid).chain(*parent).collect(),
        };
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether the command changes the level's structure (spawn, delete, reparent; § 7.3).
    #[must_use]
    pub fn structural(&self) -> bool {
        matches!(
            self,
            Self::Subtrees { .. } | Self::Spawn { .. } | Self::Delete { .. } | Self::Reparent { .. }
        )
    }
}

/// One committed command broadcast (§ 6.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitFrame {
    /// Session epoch.
    pub epoch: u64,
    /// Commit sequence, strictly increasing per epoch.
    pub seq: u64,
    /// Authoring participant id.
    pub author: u64,
    /// The request that produced it.
    pub request_id: RequestId,
    /// The level it applied to.
    pub document: CommitDocument,
    /// The encoded command.
    pub command: EditCommand,
    /// Entities it touched.
    pub affected: Vec<Guid>,
    /// Resulting per-entity revisions.
    pub revisions: BTreeMap<Guid, u64>,
    /// Resulting level revision.
    pub level_revision: u64,
    /// The request a compensating command reverts (§ 7.5), if any.
    pub undo_of: Option<RequestId>,
}

/// The recorded outcome of a request, or a channel refusal when `request_id` is null.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultFrame {
    /// The request answered; `None` for a channel-level refusal (a refused `hello`).
    pub request_id: Option<RequestId>,
    /// `None` on success; else a lowercase `collab_*` refusal code.
    pub code: Option<String>,
    /// The commit sequence on success.
    pub seq: Option<u64>,
    /// Human-readable detail.
    pub message: String,
    /// The success payload or the recovery data (current revisions, holder, ...).
    pub data: Value,
}

/// Lease and claim table changes (§ 7.2, § 9.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseAction {
    /// A lease or claim was granted.
    Grant,
    /// The holder released it.
    Release,
    /// It ran out.
    Expire,
}

/// One manifest row (§ 9.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestRow {
    /// Path under the primary asset root.
    pub path: String,
    /// BLAKE3 hex of the file.
    pub hash: String,
    /// Bytes.
    pub size: u64,
    /// BLAKE3 hex of the `.meta`, when there is one.
    pub meta_hash: Option<String>,
}

/// An edit-channel frame body (§ 4.2). `v` is not a field here: [`encode_body`] adds it and
/// [`decode_body`] checks and removes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    /// Client → host admission binding.
    Hello {
        /// The epoch the client last saw (`0` = none).
        epoch: u64,
        /// Last applied sequence of that epoch.
        after: u64,
        /// Requested capabilities.
        capabilities: Vec<Capability>,
        /// The accepted presence join's nonce.
        nonce: Guid,
    },
    /// Host → client: sent only to a validated binding.
    Welcome {
        /// Accepted epoch.
        epoch: u64,
        /// The participant id bound at acceptance.
        participant: u64,
        /// The host's current commit sequence.
        seq: u64,
        /// Granted scope.
        scope: Vec<Capability>,
        /// Digest of the lease table (hex).
        lease_digest: String,
        /// The one document the session edits; the participant's requests name it.
        document: Document,
    },
    /// Client → host edit request.
    Request(RequestFrame),
    /// Host → client recorded outcome.
    Result(ResultFrame),
    /// Host → all committed command.
    Commit(CommitFrame),
    /// Host → all lease or claim change.
    Lease {
        /// What happened.
        action: LeaseAction,
        /// Holder participant id.
        holder: u64,
        /// Leased entity, for an entity lease.
        entity: Option<Guid>,
        /// Claimed asset path, for a claim.
        path: Option<String>,
        /// Pump steps left, for a grant.
        ttl_steps: Option<u64>,
        /// Whether manipulation, rather than ordinary channel traffic, refreshes this lease.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gesture: bool,
    },
    /// Host → client scope change.
    Scope {
        /// Participant whose scope changed.
        participant: u64,
        /// The new capability set.
        capabilities: Vec<Capability>,
    },
    /// Client → host: everything after `after`, please.
    ResyncRequest {
        /// Last sequence the client applied.
        after: u64,
    },
    /// Host → client replay-buffer rows.
    ResyncReplay {
        /// Session epoch.
        epoch: u64,
        /// Commits in sequence order.
        commits: Vec<CommitFrame>,
        /// Whether this is the last replay frame of the answer.
        last: bool,
    },
    /// Host → client: one part of a world snapshot (§ 6.6).
    Snapshot {
        /// Session epoch.
        epoch: u64,
        /// The sequence the snapshot reflects.
        seq: u64,
        /// Zero-based part index.
        part: u32,
        /// Total parts.
        parts: u32,
        /// This part's slice of the snapshot JSON text.
        data: String,
    },
    /// Asset manifest (§ 9.2).
    AssetManifest {
        /// Manifest counter.
        counter: u64,
        /// Rows.
        rows: Vec<ManifestRow>,
    },
    /// One asset chunk (§ 9.2).
    AssetChunk {
        /// Path under the primary asset root.
        path: String,
        /// Byte offset of this chunk.
        offset: u64,
        /// Total file bytes.
        total: u64,
        /// BLAKE3 hex of the whole file.
        hash: String,
        /// Up to [`ASSET_CHUNK_PAYLOAD`] bytes, base64.
        bytes_b64: String,
    },
    /// Asset chunk acknowledgement (§ 9.2).
    AssetAck {
        /// Path.
        path: String,
        /// Acknowledged offset.
        offset: u64,
        /// Manifest counter after the ack.
        manifest_counter: u64,
    },
    /// Keeps the channel and the leases alive.
    Keepalive {},
}

impl Frame {
    /// The `kind` wire name.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Welcome { .. } => "welcome",
            Self::Request(_) => "request",
            Self::Result(_) => "result",
            Self::Commit(_) => "commit",
            Self::Lease { .. } => "lease",
            Self::Scope { .. } => "scope",
            Self::ResyncRequest { .. } => "resync_request",
            Self::ResyncReplay { .. } => "resync_replay",
            Self::Snapshot { .. } => "snapshot",
            Self::AssetManifest { .. } => "asset_manifest",
            Self::AssetChunk { .. } => "asset_chunk",
            Self::AssetAck { .. } => "asset_ack",
            Self::Keepalive {} => "keepalive",
        }
    }
}

/// The JSON body of `frame` with `v` set, refused when over [`MAX_PLAINTEXT`].
///
/// # Errors
/// [`FRAME_TOO_LARGE`] when the body would not fit the budget; [`SCHEMA_MISMATCH`] when it does
/// not serialize (a non-finite float in a value).
pub fn encode_body(frame: &Frame) -> Result<Vec<u8>, FrameError> {
    let mut value = serde_json::to_value(frame).map_err(|e| FrameError::schema(e.to_string()))?;
    let Value::Object(map) = &mut value else {
        return Err(FrameError::schema("a frame serializes to an object"));
    };
    map.insert("v".into(), Value::from(FRAME_VERSION));
    let body = serde_json::to_vec(&value).map_err(|e| FrameError::schema(e.to_string()))?;
    if body.len() > MAX_PLAINTEXT {
        return Err(FrameError::too_large(format!(
            "{} frame body is {} bytes; the budget is {MAX_PLAINTEXT}",
            frame.kind(),
            body.len()
        )));
    }
    Ok(body)
}

/// Prefix + body of `frame`, ready to write.
///
/// # Errors
/// As [`encode_body`].
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, FrameError> {
    let body = encode_body(frame)?;
    let len = u32::try_from(body.len()).map_err(|_| FrameError::too_large("body length"))?;
    let mut out = Vec::with_capacity(LENGTH_PREFIX + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Parses one body: an object with `v` = [`FRAME_VERSION`] and a known `kind`, no unknown fields.
///
/// # Errors
/// [`FRAME_TOO_LARGE`] over [`MAX_BODY`]; [`SCHEMA_MISMATCH`] for anything else that is wrong.
pub fn decode_body(body: &[u8]) -> Result<Frame, FrameError> {
    if body.len() > MAX_BODY {
        return Err(FrameError::too_large(format!("{} byte body", body.len())));
    }
    let value: Value = serde_json::from_slice(body).map_err(|e| FrameError::schema(e.to_string()))?;
    let Value::Object(mut map) = value else {
        return Err(FrameError::schema("a frame body is a JSON object"));
    };
    match map.remove("v") {
        Some(v) if v.as_u64() == Some(FRAME_VERSION) => {}
        Some(v) => return Err(FrameError::schema(format!("frame version {v} is not 1"))),
        None => return Err(FrameError::schema("a frame body needs `v`")),
    }
    serde_json::from_value(Value::Object(map)).map_err(|e| FrameError::schema(e.to_string()))
}

/// Reassembles frames from a byte stream that arrives in arbitrary pieces.
#[derive(Debug, Default)]
pub struct FrameReader {
    buffer: Vec<u8>,
}

impl FrameReader {
    /// An empty reader.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn declared(&self) -> Option<usize> {
        let prefix: [u8; LENGTH_PREFIX] = self.buffer.get(..LENGTH_PREFIX)?.try_into().ok()?;
        Some(u32::from_be_bytes(prefix) as usize)
    }

    /// Appends received bytes. A length prefix over [`MAX_BODY`] is refused as soon as its four
    /// bytes are present, before any of its body is buffered.
    ///
    /// # Errors
    /// [`FRAME_TOO_LARGE`].
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), FrameError> {
        self.buffer.extend_from_slice(bytes);
        self.check()
    }

    fn check(&self) -> Result<(), FrameError> {
        match self.declared() {
            Some(len) if len > MAX_BODY => Err(FrameError::too_large(format!(
                "length prefix {len} is over {MAX_BODY}"
            ))),
            _ => Ok(()),
        }
    }

    /// The next whole frame, if one has arrived.
    ///
    /// # Errors
    /// [`FRAME_TOO_LARGE`] or [`SCHEMA_MISMATCH`]; the channel closes on either.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        self.next_body()?.as_deref().map(decode_body).transpose()
    }

    /// Takes one length-delimited body, also used by the encrypted record layer.
    pub(super) fn next_body(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        self.check()?;
        let Some(len) = self.declared() else {
            return Ok(None);
        };
        let end = LENGTH_PREFIX + len;
        if self.buffer.len() < end {
            return Ok(None);
        }
        let frame = self.buffer[LENGTH_PREFIX..end].to_vec();
        self.buffer.drain(..end);
        Ok(Some(frame))
    }

    /// Bytes buffered toward the next frame.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.buffer.len()
    }

    /// Called when the stream ends: bytes of an unfinished frame (a partial length or body) are
    /// refused like an oversized one (§ 4.1).
    ///
    /// # Errors
    /// [`FRAME_TOO_LARGE`] when a partial frame is left.
    pub fn finish(&self) -> Result<(), FrameError> {
        if self.buffer.is_empty() {
            Ok(())
        } else {
            Err(FrameError::too_large(format!(
                "the stream ended inside a frame ({} bytes)",
                self.buffer.len()
            )))
        }
    }
}

/// The snapshot payload (§ 6.6), carried as JSON text split across [`Frame::Snapshot`] parts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotBody {
    /// The edit world's level snapshot, in the world adapter's JSON form.
    pub scene: Value,
    /// The session document this snapshot belongs to (project and level id).
    pub document: Document,
    /// Per-entity revisions.
    pub revisions: BTreeMap<Guid, u64>,
    /// Level revision.
    pub level_revision: u64,
    /// The sequence the snapshot reflects.
    pub seq: u64,
    /// Lease table digest (hex).
    pub lease_digest: String,
    /// Asset manifest digest (hex), when asset replication is active.
    pub manifest_digest: Option<String>,
}

/// Largest snapshot text slice one [`Frame::Snapshot`] carries; JSON escaping can at most double
/// it on the wire (control characters aside, which the scene text does not contain), and the
/// result still fits [`MAX_PLAINTEXT`].
pub const SNAPSHOT_PART: usize = 256 * 1024;

/// Splits `body` into snapshot frames of at most [`SNAPSHOT_PART`] text bytes each, on character
/// boundaries.
///
/// # Errors
/// [`SCHEMA_MISMATCH`] when the body does not serialize; [`FRAME_TOO_LARGE`] past `u32::MAX` parts.
pub fn snapshot_frames(epoch: u64, body: &SnapshotBody) -> Result<Vec<Frame>, FrameError> {
    let text = serde_json::to_string(body).map_err(|e| FrameError::schema(e.to_string()))?;
    let mut parts: Vec<String> = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let mut cut = rest.len().min(SNAPSHOT_PART);
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        parts.push(rest[..cut].to_owned());
        rest = &rest[cut..];
    }
    if parts.is_empty() {
        parts.push(String::new());
    }
    let count = u32::try_from(parts.len()).map_err(|_| FrameError::too_large("snapshot parts"))?;
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(i, data)| Frame::Snapshot {
            epoch,
            seq: body.seq,
            part: i as u32,
            parts: count,
            data,
        })
        .collect())
}
