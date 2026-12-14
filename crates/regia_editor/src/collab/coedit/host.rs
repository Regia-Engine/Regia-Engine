// SPDX-License-Identifier: MPL-2.0
//! The host side of the edit channel: admission binding, the request pipeline, commit broadcast,
//! the session log, the replay buffer and resync (spec 127 § 4.2, § 6.2-6.6).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;

use regia_core::id::Guid;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::frame::{
    self, Capability, CommitDocument, CommitFrame, Document, EditCommand, Frame, FrameReader, MAX_AFFECTED,
    MAX_TEXT, RequestFrame, RequestId, ResultFrame, SCHEMA_MISMATCH, SnapshotBody,
};
use super::{
    AdmissionState, Admissions, Author, CROSS_DOCUMENT, DEDUP_ENTRIES, EditWorld, FRAMES_PER_STEP, HOST_LEFT,
    KEEPALIVE_STEPS, LOG_ROWS, PARTICIPANT_MISMATCH, REPLAY_BYTES, REPLAY_COMMITS, REQUESTS_PER_STEP,
    Refusal, SCOPE, SEND_BUFFER, SILENCE_STEPS, SLOW_CONSUMER, STALE_EPOCH, STALE_REVISION, TARGET_GONE,
    TIMEOUT, TOO_MANY_TARGETS, UNKNOWN_PARTICIPANT, same_endpoint,
};

/// A channel handle on the host.
pub type ChannelId = u64;

/// The lease seam of § 6.3 step 6. [`StubLeases`] is the default until entity leases are enabled.
pub trait LeaseSeam {
    /// Acquires leases on `entities` (sorted, deduplicated) for `participant`, all or nothing.
    ///
    /// # Errors
    /// `collab_locked` naming one blocking entity and its holder.
    fn acquire(&mut self, participant: u64, entities: &[Guid]) -> Result<(), Refusal>;
    /// The lease table digest announced in `welcome` and snapshots (hex).
    fn digest(&self) -> String;
}

/// Stub lease seam: every acquire succeeds and nothing is held until entity leases are enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct StubLeases;

impl LeaseSeam for StubLeases {
    fn acquire(&mut self, _participant: u64, _entities: &[Guid]) -> Result<(), Refusal> {
        Ok(())
    }

    fn digest(&self) -> String {
        blake3::hash(b"regia.coedit.leases.v1:").to_hex()[..16].to_owned()
    }
}

/// One session-log row (§ 6.5): what `editor.collab_log` and the panel show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRow {
    /// Commit sequence.
    pub seq: u64,
    /// Author participant id.
    pub author: u64,
    /// The edit method.
    pub method: String,
    /// Entities the commit touched.
    pub affected: Vec<Guid>,
    /// `committed` (refusals are answered, not logged).
    pub outcome: String,
}

/// Counters for `editor.collab_participants` and the soak lanes (§ 14).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HostCounters {
    /// Requests received (all participants, the host's own included).
    pub requests: u64,
    /// Commits made.
    pub commits: u64,
    /// Duplicate requests answered from the request-id cache.
    pub duplicates: u64,
    /// Refusals by code.
    pub refusals: BTreeMap<String, u64>,
    /// Resync answers sent from the replay buffer.
    pub replays: u64,
    /// Snapshot resyncs sent.
    pub snapshots: u64,
    /// Bytes received on edit channels.
    pub bytes_in: u64,
    /// Bytes queued on edit channels.
    pub bytes_out: u64,
    /// Whole-level snapshots pushed after a host edit outside the pipeline
    /// ([`EditHost::push_snapshot`]).
    pub pushed_snapshots: u64,
}

struct Channel {
    peer: SocketAddr,
    reader: FrameReader,
    binding: Option<u64>,
    outbox: Vec<u8>,
    closed: Option<&'static str>,
    last_heard: u64,
    last_sent: u64,
}

/// The `(participant, request_id)` → recorded result cache: bounded, least recently used out.
#[derive(Default)]
struct RequestCache {
    entries: HashMap<RequestId, (u64, ResultFrame)>,
    order: BTreeMap<u64, RequestId>,
    clock: u64,
}

impl RequestCache {
    fn get(&mut self, id: &RequestId) -> Option<ResultFrame> {
        self.clock += 1;
        let (stamp, result) = self.entries.get_mut(id)?;
        self.order.remove(stamp);
        *stamp = self.clock;
        self.order.insert(self.clock, id.clone());
        Some(result.clone())
    }

    fn insert(&mut self, id: RequestId, result: ResultFrame) {
        self.clock += 1;
        if let Some((old, _)) = self.entries.remove(&id) {
            self.order.remove(&old);
        }
        while self.entries.len() >= DEDUP_ENTRIES {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.insert(self.clock, id.clone());
        self.entries.insert(id, (self.clock, result));
    }
}

/// The last [`REPLAY_COMMITS`] commits or [`REPLAY_BYTES`] of them, whichever fills first.
#[derive(Default)]
struct ReplayBuffer {
    rows: VecDeque<(CommitFrame, usize)>,
    bytes: usize,
}

impl ReplayBuffer {
    fn push(&mut self, commit: CommitFrame, size: usize) {
        self.rows.push_back((commit, size));
        self.bytes += size;
        while self.rows.len() > REPLAY_COMMITS || self.bytes > REPLAY_BYTES {
            let Some((_, size)) = self.rows.pop_front() else {
                break;
            };
            self.bytes -= size;
        }
    }

    /// The commits after `after` when the buffer still holds all of them.
    fn after(&self, after: u64, head: u64) -> Option<Vec<CommitFrame>> {
        if after >= head {
            return Some(vec![]);
        }
        let first = self.rows.front()?.0.seq;
        (after.saturating_add(1) >= first).then(|| {
            self.rows
                .iter()
                .filter(|(c, _)| c.seq > after)
                .map(|(c, _)| c.clone())
                .collect()
        })
    }
}

/// The methods that replicate (§ 6.1), in their GUID-addressed wire form.
pub const EDIT_METHODS: &[&str] = &[
    "editor.set_property",
    "editor.spawn",
    "editor.delete",
    "editor.reparent",
    "editor.add_component",
    "editor.remove_component",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPropertyParams {
    guid: Guid,
    component: String,
    #[serde(default)]
    path: String,
    value: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnParams {
    #[serde(default)]
    guid: Option<Guid>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    parent: Option<Guid>,
    #[serde(default)]
    translation: Option<[f32; 3]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteParams {
    guids: Vec<Guid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReparentParams {
    guid: Guid,
    #[serde(default)]
    parent: Option<Guid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddComponentParams {
    guid: Guid,
    component: String,
    #[serde(default)]
    value: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveComponentParams {
    guid: Guid,
    component: String,
}

fn schema(message: impl Into<String>) -> Refusal {
    Refusal::new(SCHEMA_MISMATCH, message)
}

fn params<T: serde::de::DeserializeOwned>(method: &str, params: &Value) -> Result<T, Refusal> {
    serde_json::from_value(params.clone()).map_err(|e| schema(format!("{method} params: {e}")))
}

fn short_text(field: &str, text: &str) -> Result<(), Refusal> {
    if text.len() > MAX_TEXT || text.chars().any(char::is_control) {
        Err(schema(format!(
            "{field} needs at most {MAX_TEXT} bytes and no control characters"
        )))
    } else {
        Ok(())
    }
}

/// Decodes a request's method and GUID-addressed params into the command every participant
/// applies. `mint` supplies the GUID of a spawned entity when the request proposes none.
///
/// # Errors
/// `collab_schema_mismatch` for an unknown method or params that do not fit it.
pub fn command_from_request(
    method: &str,
    value: &Value,
    mint: impl FnOnce() -> Guid,
) -> Result<EditCommand, Refusal> {
    let command = match method {
        "editor.set_property" => {
            let p: SetPropertyParams = params(method, value)?;
            short_text("component", &p.component)?;
            short_text("path", &p.path)?;
            EditCommand::SetProperty {
                guid: p.guid,
                component: p.component,
                path: p.path,
                value: p.value,
            }
        }
        "editor.spawn" => {
            let p: SpawnParams = params(method, value)?;
            let name = p.name.unwrap_or_else(|| "New entity".into());
            short_text("name", &name)?;
            let translation = p.translation.unwrap_or([0.0; 3]);
            if translation.iter().any(|v| !v.is_finite()) {
                return Err(schema("translation must be finite"));
            }
            EditCommand::Spawn {
                guid: p.guid.filter(|g| !g.is_nil()).unwrap_or_else(mint),
                name,
                parent: p.parent,
                translation,
            }
        }
        "editor.delete" => {
            let p: DeleteParams = params(method, value)?;
            if p.guids.is_empty() || p.guids.len() > MAX_AFFECTED {
                return Err(schema("delete takes 1-256 guids"));
            }
            EditCommand::Delete { guids: p.guids }
        }
        "editor.reparent" => {
            let p: ReparentParams = params(method, value)?;
            if p.parent == Some(p.guid) {
                return Err(schema("an entity cannot be its own parent"));
            }
            EditCommand::Reparent {
                guid: p.guid,
                parent: p.parent,
            }
        }
        "editor.add_component" => {
            let p: AddComponentParams = params(method, value)?;
            short_text("component", &p.component)?;
            EditCommand::AddComponent {
                guid: p.guid,
                component: p.component,
                value: p.value,
            }
        }
        "editor.remove_component" => {
            let p: RemoveComponentParams = params(method, value)?;
            short_text("component", &p.component)?;
            EditCommand::RemoveComponent {
                guid: p.guid,
                component: p.component,
            }
        }
        other => {
            return Err(schema(format!(
                "{other} does not replicate over the edit channel (methods: {})",
                EDIT_METHODS.join(", ")
            )));
        }
    };
    if command.touched().iter().any(|g| g.is_nil()) {
        return Err(schema("guids must not be nil"));
    }
    Ok(command)
}

fn refused(request_id: Option<RequestId>, refusal: &Refusal) -> ResultFrame {
    ResultFrame {
        request_id,
        code: Some(refusal.code.to_owned()),
        seq: None,
        message: refusal.message.clone(),
        data: refusal.data.clone(),
    }
}

/// The host's edit-channel session.
pub struct EditHost<L: LeaseSeam = StubLeases> {
    epoch: u64,
    host_id: u64,
    document: Document,
    seq: u64,
    level_revision: u64,
    revisions: BTreeMap<Guid, u64>,
    channels: BTreeMap<ChannelId, Channel>,
    next_channel: ChannelId,
    scopes: BTreeMap<u64, Vec<Capability>>,
    names: BTreeMap<u64, String>,
    dedup: HashMap<u64, RequestCache>,
    replay: ReplayBuffer,
    log: VecDeque<LogRow>,
    leases: L,
    step: u64,
    ended: bool,
    /// Traffic and outcome counters.
    pub counters: HostCounters,
}

impl EditHost<StubLeases> {
    /// A session with the stub lease seam.
    #[must_use]
    pub fn new(epoch: u64, host_id: u64, document: Document) -> Self {
        Self::with_leases(epoch, host_id, document, StubLeases)
    }
}

impl<L: LeaseSeam> EditHost<L> {
    /// A session with a lease seam.
    #[must_use]
    pub fn with_leases(epoch: u64, host_id: u64, document: Document, leases: L) -> Self {
        let mut scopes = BTreeMap::new();
        scopes.insert(host_id, all_capabilities());
        Self {
            epoch,
            host_id,
            document,
            seq: 0,
            level_revision: 0,
            revisions: BTreeMap::new(),
            channels: BTreeMap::new(),
            next_channel: 1,
            scopes,
            names: BTreeMap::new(),
            dedup: HashMap::new(),
            replay: ReplayBuffer::default(),
            log: VecDeque::new(),
            leases,
            step: 0,
            ended: false,
            counters: HostCounters::default(),
        }
    }

    /// The session epoch.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The last commit sequence.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.seq
    }

    /// The level revision.
    #[must_use]
    pub fn level_revision(&self) -> u64 {
        self.level_revision
    }

    /// Per-entity revisions.
    #[must_use]
    pub fn revisions(&self) -> &BTreeMap<Guid, u64> {
        &self.revisions
    }

    /// The document the session edits.
    #[must_use]
    pub fn document(&self) -> &Document {
        &self.document
    }

    /// Updates the session's document (project and open level id). Call [`Self::push_snapshot`]
    /// immediately after so every participant receives the new level and its document id.
    pub fn set_document(&mut self, document: Document) {
        if self.document != document {
            self.document = document;
            self.revisions.clear();
        }
    }

    /// The session log, oldest first (bounded).
    pub fn log(&self) -> impl Iterator<Item = &LogRow> {
        self.log.iter()
    }

    /// The lease seam.
    pub fn leases_mut(&mut self) -> &mut L {
        &mut self.leases
    }

    /// Names participants for undo labels (from the presence roster).
    pub fn set_name(&mut self, participant: u64, name: &str) {
        self.names.insert(participant, name.to_owned());
    }

    fn author(&self, id: u64) -> Author {
        let label = match self.names.get(&id) {
            Some(name) => format!("{name} (participant {id})"),
            None => format!("participant {id}"),
        };
        Author {
            id,
            label,
            remote: id != self.host_id,
        }
    }

    /// Accepts a new edit-channel connection from `peer`. Nothing but a valid `hello` is read
    /// from it until it is bound.
    pub fn open_channel(&mut self, peer: SocketAddr) -> ChannelId {
        let id = self.next_channel;
        self.next_channel += 1;
        self.channels.insert(
            id,
            Channel {
                peer,
                reader: FrameReader::new(),
                binding: None,
                outbox: Vec::new(),
                closed: None,
                last_heard: self.step,
                last_sent: self.step,
            },
        );
        id
    }

    /// Bytes received on `channel`. A frame-size violation closes it at once.
    pub fn receive(&mut self, channel: ChannelId, bytes: &[u8]) {
        let step = self.step;
        let Some(ch) = self.channels.get_mut(&channel) else {
            return;
        };
        if ch.closed.is_some() || bytes.is_empty() {
            return;
        }
        self.counters.bytes_in += bytes.len() as u64;
        ch.last_heard = step;
        if let Err(error) = ch.reader.push(bytes) {
            ch.closed = Some(error.code);
            *self.counters.refusals.entry(error.code.into()).or_default() += 1;
        }
    }

    /// Bytes to write to `channel`'s socket (drained).
    pub fn take_output(&mut self, channel: ChannelId) -> Vec<u8> {
        self.channels
            .get_mut(&channel)
            .map(|ch| std::mem::take(&mut ch.outbox))
            .unwrap_or_default()
    }

    /// Why `channel` closed, if it did. A closed channel may still have output to flush (a
    /// refusal), then the transport drops it.
    #[must_use]
    pub fn closed(&self, channel: ChannelId) -> Option<&'static str> {
        self.channels.get(&channel).and_then(|c| c.closed)
    }

    /// The participant `channel` is bound to.
    #[must_use]
    pub fn binding(&self, channel: ChannelId) -> Option<u64> {
        self.channels.get(&channel).and_then(|c| c.binding)
    }

    /// Forgets a channel the transport has dropped. Its participant becomes an observer.
    pub fn drop_channel(&mut self, channel: ChannelId) {
        if let Some(ch) = self.channels.remove(&channel)
            && let Some(id) = ch.binding
        {
            self.scopes.remove(&id);
        }
    }

    /// Closes `channel` (the transport saw an error or EOF).
    pub fn close_channel(&mut self, channel: ChannelId, code: &'static str) {
        if let Some(ch) = self.channels.get_mut(&channel)
            && ch.closed.is_none()
        {
            ch.closed = Some(code);
        }
    }

    /// Participants with an open, bound edit channel. Accepted participants missing here are
    /// observers (§ 3: the channel died, presence continues).
    #[must_use]
    pub fn edit_channels(&self) -> BTreeSet<u64> {
        self.channels
            .values()
            .filter(|c| c.closed.is_none())
            .filter_map(|c| c.binding)
            .collect()
    }

    /// A participant's scope: the host always has every capability; a participant without an open
    /// edit channel collapses to `observe` (§ 3).
    #[must_use]
    pub fn scope(&self, participant: u64) -> Vec<Capability> {
        if participant == self.host_id {
            return all_capabilities();
        }
        if self.edit_channels().contains(&participant) {
            self.scopes.get(&participant).cloned().unwrap_or_default()
        } else {
            vec![Capability::Observe]
        }
    }

    /// Ends the session everywhere (host leaves): every channel closes `collab_host_left`.
    /// Committed work stays (§ 7.6).
    pub fn end(&mut self) {
        self.ended = true;
        for ch in self.channels.values_mut() {
            if ch.closed.is_none() {
                ch.closed = Some(HOST_LEFT);
            }
        }
    }

    fn send(&mut self, channel: ChannelId, frame: &Frame) {
        let step = self.step;
        let Some(ch) = self.channels.get_mut(&channel) else {
            return;
        };
        if ch.closed.is_some() && !matches!(frame, Frame::Result(_)) {
            return;
        }
        match frame::encode_frame(frame) {
            Ok(bytes) => {
                if ch.outbox.len() + bytes.len() > SEND_BUFFER {
                    ch.closed = Some(SLOW_CONSUMER);
                    *self.counters.refusals.entry(SLOW_CONSUMER.into()).or_default() += 1;
                    return;
                }
                self.counters.bytes_out += bytes.len() as u64;
                ch.outbox.extend_from_slice(&bytes);
                ch.last_sent = step;
            }
            Err(error) => {
                tracing::warn!(target: "regia_editor", "coedit: {error}");
            }
        }
    }

    fn close_with(&mut self, channel: ChannelId, refusal: &Refusal) {
        *self.counters.refusals.entry(refusal.code.into()).or_default() += 1;
        if let Some(ch) = self.channels.get_mut(&channel) {
            ch.closed = Some(refusal.code);
        }
        // The refusal travels as a result frame with a null request id, then the channel closes.
        self.send(channel, &Frame::Result(refused(None, refusal)));
    }

    /// One pump step: reads buffered frames (bounded per channel), closes silent channels and
    /// sends keepalives. `step` is the pump's virtual time.
    pub fn pump(&mut self, step: u64, admissions: &dyn Admissions, world: &mut dyn EditWorld) {
        let _span = tracing::info_span!(target: "regia_editor", "coedit::pump", role = "host").entered();
        self.step = step;
        let ids: Vec<ChannelId> = self.channels.keys().copied().collect();
        for id in ids {
            self.pump_channel(id, admissions, world);
        }
    }

    fn pump_channel(&mut self, id: ChannelId, admissions: &dyn Admissions, world: &mut dyn EditWorld) {
        let step = self.step;
        let mut requests = 0;
        for _ in 0..FRAMES_PER_STEP {
            let Some(ch) = self.channels.get_mut(&id) else {
                return;
            };
            if ch.closed.is_some() || requests >= REQUESTS_PER_STEP {
                break;
            }
            let frame = match ch.reader.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    ch.closed = Some(error.code);
                    *self.counters.refusals.entry(error.code.into()).or_default() += 1;
                    return;
                }
            };
            if matches!(frame, Frame::Request(_)) {
                requests += 1;
            }
            self.handle(id, frame, admissions, world);
        }
        let Some(ch) = self.channels.get_mut(&id) else {
            return;
        };
        if ch.closed.is_some() {
            return;
        }
        if step.saturating_sub(ch.last_heard) >= SILENCE_STEPS {
            ch.closed = Some(TIMEOUT);
            return;
        }
        if ch.binding.is_some() && step.saturating_sub(ch.last_sent) >= KEEPALIVE_STEPS {
            self.send(id, &Frame::Keepalive {});
        }
    }

    fn handle(
        &mut self,
        id: ChannelId,
        frame: Frame,
        admissions: &dyn Admissions,
        world: &mut dyn EditWorld,
    ) {
        let Some(ch) = self.channels.get(&id) else { return };
        let Some(bound) = ch.binding else {
            // The admission binding comes before anything else on the channel (§ 4.2).
            match frame {
                Frame::Hello {
                    epoch, after, nonce, ..
                } => self.hello(id, (epoch, after, nonce), admissions, world),
                other => self.close_with(
                    id,
                    &Refusal::new(
                        UNKNOWN_PARTICIPANT,
                        format!(
                            "{} before hello: the channel needs an admission binding first",
                            other.kind()
                        ),
                    ),
                ),
            }
            return;
        };
        match frame {
            Frame::Request(request) => {
                let (result, commit) = self.process(bound, request, world);
                if let Some(commit) = commit {
                    self.broadcast(&Frame::Commit(commit));
                }
                self.send(id, &Frame::Result(result));
            }
            Frame::ResyncRequest { after } => self.resync(id, after, world),
            Frame::Keepalive {} => {}
            Frame::AssetManifest { .. } | Frame::AssetChunk { .. } | Frame::AssetAck { .. } => {
                // Asset replication is not enabled yet; refuse asset frames explicitly rather than
                // dropping them.
                *self
                    .counters
                    .refusals
                    .entry("collab_asset_bad_params".into())
                    .or_default() += 1;
                self.send(
                    id,
                    &Frame::Result(refused(
                        None,
                        &Refusal::new(
                            "collab_asset_bad_params",
                            "asset replication is not in this build",
                        ),
                    )),
                );
            }
            other => self.close_with(
                id,
                &Refusal::new(
                    SCHEMA_MISMATCH,
                    format!("a client does not send {}", other.kind()),
                ),
            ),
        }
    }

    /// The admission binding (§ 4.2): `(epoch, after, nonce)` from the client's `hello`.
    fn hello(
        &mut self,
        id: ChannelId,
        (epoch, after, nonce): (u64, u64, Guid),
        admissions: &dyn Admissions,
        world: &mut dyn EditWorld,
    ) {
        let Some(peer) = self.channels.get(&id).map(|c| c.peer) else {
            return;
        };
        let row = admissions.lookup(nonce);
        let refusal = match row {
            None => Some("the nonce names no current presence join (unknown or expired)"),
            Some(row) if row.state == AdmissionState::Pending => Some("the join is still pending"),
            Some(row) if row.state == AdmissionState::Rejected => Some("the join was rejected"),
            Some(row) if !same_endpoint(peer, row.endpoint) => {
                Some("the join was accepted from another endpoint")
            }
            Some(row) if self.edit_channels().contains(&row.participant) => {
                Some("that participant already has an open edit channel")
            }
            Some(row) if row.participant == self.host_id || row.participant == 0 => {
                Some("the host does not join its own session")
            }
            Some(_) => None,
        };
        let (Some(row), None) = (row, refusal) else {
            let message = refusal.unwrap_or("unknown participant");
            self.close_with(id, &Refusal::new(UNKNOWN_PARTICIPANT, message));
            return;
        };
        let participant = row.participant;
        if let Some(ch) = self.channels.get_mut(&id) {
            ch.binding = Some(participant);
        }
        // Grant `observe` and `edit` until per-participant scope tables are enabled.
        let scope = vec![Capability::Observe, Capability::Edit];
        self.scopes.insert(participant, scope.clone());
        let welcome = Frame::Welcome {
            epoch: self.epoch,
            participant,
            seq: self.seq,
            scope,
            lease_digest: self.leases.digest(),
            document: self.document.clone(),
        };
        self.send(id, &welcome);
        if epoch != self.epoch {
            // A joiner from another (or no) epoch starts from the host's world, not from its own.
            self.send_snapshot(id, world);
        } else if after > self.seq {
            self.send_snapshot(id, world);
        }
    }

    /// Runs one request through the § 6.3 pipeline for a participant bound to `bound`.
    fn process(
        &mut self,
        bound: u64,
        request: RequestFrame,
        world: &mut dyn EditWorld,
    ) -> (ResultFrame, Option<CommitFrame>) {
        let _span = tracing::info_span!(target: "regia_editor", "coedit::dispatch").entered();
        self.counters.requests += 1;
        // 1. The admission binding, before everything else (§ 4.2, § 6.3 step 1).
        if request.participant != bound {
            let refusal = Refusal::new(
                PARTICIPANT_MISMATCH,
                format!(
                    "this channel is bound to participant {bound}; the request names {}",
                    request.participant
                ),
            );
            *self.counters.refusals.entry(refusal.code.into()).or_default() += 1;
            return (refused(Some(request.request_id), &refusal), None);
        }
        // 2. Dedup: a retry gets the recorded result, nothing is applied again.
        if let Some(recorded) = self.dedup.entry(bound).or_default().get(&request.request_id) {
            self.counters.duplicates += 1;
            return (recorded, None);
        }
        let request_id = request.request_id.clone();
        match self.admit_and_apply(bound, request, world) {
            Ok((result, commit)) => {
                self.dedup
                    .entry(bound)
                    .or_default()
                    .insert(request_id, result.clone());
                (result, Some(commit))
            }
            Err(refusal) => {
                *self.counters.refusals.entry(refusal.code.into()).or_default() += 1;
                (refused(Some(request_id), &refusal), None)
            }
        }
    }

    fn admit_and_apply(
        &mut self,
        bound: u64,
        request: RequestFrame,
        world: &mut dyn EditWorld,
    ) -> Result<(ResultFrame, CommitFrame), Refusal> {
        // 3. Epoch.
        if request.epoch != self.epoch {
            return Err(Refusal::with_data(
                STALE_EPOCH,
                "the session epoch moved on; resync",
                json!({ "epoch": self.epoch }),
            ));
        }
        // 4. Capability (edit methods need `edit`).
        if !self.scope(bound).contains(&Capability::Edit) {
            return Err(Refusal::new(SCOPE, "editing needs the edit capability"));
        }
        // 5. Validation: document, bounds, schema, targets, revisions.
        if request.document != self.document {
            return Err(Refusal::with_data(
                CROSS_DOCUMENT,
                "a request edits only the session's level",
                json!({ "document": self.document }),
            ));
        }
        if request.affected.len() > MAX_AFFECTED {
            return Err(Refusal::with_data(
                TOO_MANY_TARGETS,
                format!(
                    "{} affected entities; at most {MAX_AFFECTED}",
                    request.affected.len()
                ),
                json!({ "max": MAX_AFFECTED }),
            ));
        }
        let command = command_from_request(&request.method, &request.params, Guid::new_random)?;
        let mut affected: Vec<Guid> = request.affected.clone();
        affected.sort_unstable();
        affected.dedup();
        if let Some(missing) = command
            .touched()
            .into_iter()
            .find(|g| affected.binary_search(g).is_err())
        {
            return Err(schema(format!(
                "affected must list every touched entity ({missing} is missing)"
            )));
        }
        if let Some(gone) = command.touched().into_iter().find(|g| !world.exists(*g)) {
            return Err(Refusal::with_data(
                TARGET_GONE,
                format!("entity {gone} does not exist"),
                json!({ "entity": gone }),
            ));
        }
        if let EditCommand::Spawn { guid, .. } = &command
            && world.exists(*guid)
        {
            return Err(schema(format!("entity {guid} already exists")));
        }
        let stale_entities: BTreeMap<Guid, u64> = affected
            .iter()
            .filter(|g| {
                request.base.entities.get(*g).copied().unwrap_or(0)
                    != self.revisions.get(*g).copied().unwrap_or(0)
            })
            .map(|g| (*g, self.revisions.get(g).copied().unwrap_or(0)))
            .collect();
        let stale_level = command.structural() && request.base.level != self.level_revision;
        if !stale_entities.is_empty() || stale_level {
            let current: BTreeMap<Guid, u64> = affected
                .iter()
                .map(|g| (*g, self.revisions.get(g).copied().unwrap_or(0)))
                .collect();
            return Err(Refusal::with_data(
                STALE_REVISION,
                "the edit was built against older revisions; refresh and re-apply",
                json!({ "level": self.level_revision, "entities": current }),
            ));
        }
        // 6. Leases (stub until entity leases are enabled), all or nothing in GUID order.
        self.leases.acquire(bound, &affected)?;
        // 7. Apply through the edit world's undo stack.
        let author = self.author(bound);
        {
            let _apply = tracing::info_span!(target: "regia_editor", "coedit::apply").entered();
            world.apply(&command, &author)?;
        }
        Ok(self.commit(bound, request.request_id, request.method, command, affected))
    }

    fn commit(
        &mut self,
        author: u64,
        request_id: RequestId,
        method: String,
        command: EditCommand,
        mut affected: Vec<Guid>,
    ) -> (ResultFrame, CommitFrame) {
        let spawned = match &command {
            EditCommand::Spawn { guid, .. } => Some(*guid),
            _ => None,
        };
        if let Some(guid) = spawned
            && let Err(at) = affected.binary_search(&guid)
        {
            affected.insert(at, guid);
        }
        let mut revisions = BTreeMap::new();
        for guid in &affected {
            let revision = self.revisions.entry(*guid).or_default();
            *revision += 1;
            revisions.insert(*guid, *revision);
        }
        if command.structural() {
            self.level_revision += 1;
        }
        self.seq += 1;
        let commit = CommitFrame {
            epoch: self.epoch,
            seq: self.seq,
            author,
            request_id: request_id.clone(),
            document: CommitDocument {
                level: self.document.level.clone(),
            },
            command,
            affected: affected.clone(),
            revisions: revisions.clone(),
            level_revision: self.level_revision,
            undo_of: None,
        };
        let size = frame::encode_body(&Frame::Commit(commit.clone())).map_or(0, |b| b.len());
        self.replay.push(commit.clone(), size);
        self.log.push_back(LogRow {
            seq: self.seq,
            author,
            method,
            affected,
            outcome: "committed".into(),
        });
        while self.log.len() > LOG_ROWS {
            self.log.pop_front();
        }
        self.counters.commits += 1;
        let result = ResultFrame {
            request_id: Some(request_id),
            code: None,
            seq: Some(self.seq),
            message: "committed".into(),
            data: json!({ "revisions": revisions, "level_revision": self.level_revision, "spawned": spawned }),
        };
        (result, commit)
    }

    fn broadcast(&mut self, frame: &Frame) {
        let bound: Vec<ChannelId> = self
            .channels
            .iter()
            .filter(|(_, c)| c.binding.is_some() && c.closed.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in bound {
            self.send(id, frame);
        }
    }

    /// The host's own edit: the same pipeline, bound to the host's id; the commit goes to every
    /// participant.
    pub fn submit_local(&mut self, request: RequestFrame, world: &mut dyn EditWorld) -> ResultFrame {
        let (result, commit) = self.process(self.host_id, request, world);
        if let Some(commit) = commit {
            self.broadcast(&Frame::Commit(commit));
        }
        result
    }

    /// Builds a request for the host's own edit against the current revisions.
    #[must_use]
    pub fn local_request(
        &self,
        request_id: RequestId,
        method: &str,
        params: Value,
        affected: Vec<Guid>,
    ) -> RequestFrame {
        let entities = affected
            .iter()
            .map(|g| (*g, self.revisions.get(g).copied().unwrap_or(0)))
            .collect();
        RequestFrame {
            epoch: self.epoch,
            request_id,
            participant: self.host_id,
            document: self.document.clone(),
            base: frame::Base {
                level: self.level_revision,
                entities,
            },
            affected,
            method: method.into(),
            params,
        }
    }

    fn resync(&mut self, id: ChannelId, after: u64, world: &mut dyn EditWorld) {
        let _span = tracing::info_span!(target: "regia_editor", "coedit::resync").entered();
        // `after: 0` asks for a snapshot (a fresh or diverged world); otherwise replay when the
        // buffer still holds everything after `after`.
        match (after > 0 && after <= self.seq)
            .then(|| self.replay.after(after, self.seq))
            .flatten()
        {
            Some(commits) => {
                self.counters.replays += 1;
                self.send_replay(id, commits);
            }
            None => self.send_snapshot(id, world),
        }
    }

    fn send_replay(&mut self, id: ChannelId, commits: Vec<CommitFrame>) {
        // Split across frames of the § 4.1 budget: fill a frame until the next row would not fit.
        let mut batch: Vec<CommitFrame> = Vec::new();
        let mut batch_bytes = 0;
        let budget = frame::MAX_PLAINTEXT - 256;
        for commit in commits {
            let size = frame::encode_body(&Frame::Commit(commit.clone())).map_or(budget, |b| b.len());
            if !batch.is_empty() && batch_bytes + size > budget {
                let rows = std::mem::take(&mut batch);
                self.send(
                    id,
                    &Frame::ResyncReplay {
                        epoch: self.epoch,
                        commits: rows,
                        last: false,
                    },
                );
                batch_bytes = 0;
            }
            batch_bytes += size;
            batch.push(commit);
        }
        self.send(
            id,
            &Frame::ResyncReplay {
                epoch: self.epoch,
                commits: batch,
                last: true,
            },
        );
    }

    fn send_snapshot(&mut self, id: ChannelId, world: &mut dyn EditWorld) {
        let scene = match world.snapshot() {
            Ok(scene) => scene,
            Err(refusal) => {
                self.close_with(id, &refusal);
                return;
            }
        };
        let body = SnapshotBody {
            scene,
            document: self.document.clone(),
            revisions: self.revisions.clone(),
            level_revision: self.level_revision,
            seq: self.seq,
            lease_digest: self.leases.digest(),
            manifest_digest: None,
        };
        match frame::snapshot_frames(self.epoch, &body) {
            Ok(frames) => {
                self.counters.snapshots += 1;
                for f in frames {
                    self.send(id, &f);
                }
            }
            Err(error) => self.close_with(id, &Refusal::new(error.code, error.detail)),
        }
    }

    /// Whether the session ended (host left).
    #[must_use]
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// The host's world changed outside the pipeline (a local UI edit, an undo or redo, a method
    /// that does not replicate): there is no command to commit, so every open channel is sent the
    /// whole level as a snapshot. The level revision moves (a structural request built against the
    /// old state is stale), and the replay buffer is emptied so a later resync after an older
    /// sequence also gets the snapshot rather than a replay that lacks this change.
    pub fn push_snapshot(&mut self, world: &mut dyn EditWorld) {
        let _span = tracing::info_span!(target: "regia_editor", "coedit::push_snapshot").entered();
        self.level_revision += 1;
        self.replay = ReplayBuffer::default();
        self.counters.pushed_snapshots += 1;
        let bound: Vec<ChannelId> = self
            .channels
            .iter()
            .filter(|(_, c)| c.binding.is_some() && c.closed.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in bound {
            self.send_snapshot(id, world);
        }
    }
}

fn all_capabilities() -> Vec<Capability> {
    vec![
        Capability::Observe,
        Capability::Edit,
        Capability::AssetsRead,
        Capability::AssetsWrite,
    ]
}
