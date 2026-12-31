// SPDX-License-Identifier: MPL-2.0
//! The participant side of the edit channel: `hello`, in-order commit application as remote undo
//! entries, gap detection, replay and snapshot resync (spec 127 § 4.2, § 6.5, § 6.6).

use std::collections::{BTreeMap, VecDeque};

use regia_core::id::Guid;
use serde_json::Value;

use super::frame::{
    self, Base, Capability, CommitFrame, Document, EditCommand, Frame, FrameReader, RequestFrame, RequestId,
    ResultFrame, SCHEMA_MISMATCH, SnapshotBody,
};
use super::host::LogRow;
use super::{
    Author, EditWorld, KEEPALIVE_STEPS, LOG_ROWS, REPLAY_COMMITS, SEND_BUFFER, SILENCE_STEPS, SLOW_CONSUMER,
    TIMEOUT,
};

/// Results a client keeps for its own requests (oldest dropped first).
pub const KEPT_RESULTS: usize = 1_024;

/// Counters for `editor.collab_participants`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ClientCounters {
    /// Requests sent.
    pub requests: u64,
    /// Commits applied (own and remote).
    pub commits: u64,
    /// Resync requests sent.
    pub resyncs: u64,
    /// Snapshots applied.
    pub snapshots: u64,
    /// Bytes received.
    pub bytes_in: u64,
    /// Bytes queued to send.
    pub bytes_out: u64,
    /// Local edits made outside the edit channel that a snapshot resync put back
    /// ([`EditClient::revert_local_edits`]).
    pub reverted_local_edits: u64,
}

struct QueuedRequest {
    request: RequestFrame,
    /// Client's `level_revision` when this request was queued, so intra-package structural bumps
    /// are preserved when rebasing after a same-document snapshot.
    queued_level: u64,
    /// Client's per-entity revisions when this request was queued, for each entity in
    /// `request.base.entities`.
    queued_entities: BTreeMap<Guid, u64>,
}

/// A participant's edit-channel session.
pub struct EditClient {
    nonce: Guid,
    document: Document,
    hello_epoch: u64,
    epoch: u64,
    participant: Option<u64>,
    scope: Vec<Capability>,
    applied: u64,
    level_revision: u64,
    revisions: BTreeMap<Guid, u64>,
    reader: FrameReader,
    outbox: Vec<u8>,
    closed: Option<String>,
    syncing: bool,
    awaiting_snapshot: bool,
    stash: BTreeMap<u64, CommitFrame>,
    snapshot_parts: Vec<String>,
    snapshot_head: Option<(u64, u32)>,
    queued: VecDeque<QueuedRequest>,
    results: BTreeMap<RequestId, ResultFrame>,
    result_order: VecDeque<RequestId>,
    pub(super) own: super::OwnHistory,
    pub(super) holds: super::leases::LeaseTable,
    pub(super) manifest: Vec<frame::ManifestRow>,
    pub(super) manifest_counter: u64,
    names: BTreeMap<u64, String>,
    log: VecDeque<LogRow>,
    step: u64,
    last_heard: u64,
    last_sent: u64,
    /// Traffic counters.
    pub counters: ClientCounters,
}

impl EditClient {
    /// A client for an accepted presence join (`nonce`). `previous` is the `(epoch, last applied
    /// sequence)` of a world this machine already holds for the session, if any; without one the
    /// host answers the `hello` with a snapshot. The session's document comes with `welcome`.
    #[must_use]
    pub fn new(nonce: Guid, previous: Option<(u64, u64)>) -> Self {
        let (hello_epoch, applied) = previous.unwrap_or((0, 0));
        let mut client = Self {
            nonce,
            document: Document {
                project: String::new(),
                level: String::new(),
            },
            hello_epoch,
            epoch: 0,
            participant: None,
            scope: vec![],
            applied,
            level_revision: 0,
            revisions: BTreeMap::new(),
            reader: FrameReader::new(),
            outbox: Vec::new(),
            closed: None,
            syncing: true,
            awaiting_snapshot: false,
            stash: BTreeMap::new(),
            snapshot_parts: Vec::new(),
            snapshot_head: None,
            queued: VecDeque::new(),
            results: BTreeMap::new(),
            result_order: VecDeque::new(),
            own: Default::default(),
            holds: Default::default(),
            manifest: Vec::new(),
            manifest_counter: 0,
            names: BTreeMap::new(),
            log: VecDeque::new(),
            step: 0,
            last_heard: 0,
            last_sent: 0,
            counters: ClientCounters::default(),
        };
        client.send(&Frame::Hello {
            epoch: hello_epoch,
            after: applied,
            capabilities: vec![Capability::Observe, Capability::Edit],
            nonce,
        });
        client
    }

    pub(super) fn manifest_digest(&self) -> String {
        let mut manifest = super::assets::AssetManifest::default();
        manifest.replace_mirror(
            self.manifest_counter,
            self.manifest
                .iter()
                .map(|r| super::assets::AssetManifestRow {
                    path: r.path.clone(),
                    blake3: r.hash.clone(),
                    size: r.size,
                    meta_blake3: r.meta_hash.clone(),
                    meta_size: None,
                })
                .collect(),
        );
        manifest.digest()
    }

    pub(super) fn step_count(&self) -> u64 {
        self.step
    }

    /// The accepted epoch (`0` before `welcome`).
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The participant id the host bound (after `welcome`).
    #[must_use]
    pub fn participant(&self) -> Option<u64> {
        self.participant
    }

    /// The last applied commit sequence.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.applied
    }

    /// Whether application is paused for a resync (or the first snapshot).
    #[must_use]
    pub fn syncing(&self) -> bool {
        self.syncing
    }

    /// Why the channel closed, if it did.
    #[must_use]
    pub fn closed(&self) -> Option<&str> {
        self.closed.as_deref()
    }

    /// The session's document (empty before `welcome` unless seeded locally).
    #[must_use]
    pub fn document(&self) -> &Document {
        &self.document
    }

    /// Seeds the locally open document before `welcome` arrives, so requests queued before the
    /// initial snapshot are rebased only when the snapshot belongs to the same document.
    pub fn set_local_document(&mut self, document: Document) {
        if self.participant.is_none() {
            self.document = document;
        }
    }

    /// The granted scope.
    #[must_use]
    pub fn scope(&self) -> &[Capability] {
        &self.scope
    }

    /// The join nonce this channel presents.
    #[must_use]
    pub fn nonce(&self) -> Guid {
        self.nonce
    }

    /// Per-entity revisions as last committed.
    #[must_use]
    pub fn revisions(&self) -> &BTreeMap<Guid, u64> {
        &self.revisions
    }

    /// The level revision as last committed.
    #[must_use]
    pub fn level_revision(&self) -> u64 {
        self.level_revision
    }

    /// The session log as this machine saw it, oldest first (bounded).
    pub fn log(&self) -> impl DoubleEndedIterator<Item = &LogRow> {
        self.log.iter()
    }

    /// Names participants for undo labels (from the presence roster).
    pub fn set_name(&mut self, participant: u64, name: &str) {
        self.names.insert(participant, name.to_owned());
    }

    /// The recorded result of one of this client's requests, once it arrived.
    #[must_use]
    pub fn result(&self, id: &RequestId) -> Option<&ResultFrame> {
        self.results.get(id)
    }

    fn author(&self, id: u64) -> Author {
        let label = match self.names.get(&id) {
            Some(name) => format!("{name} (participant {id})"),
            None => format!("participant {id}"),
        };
        Author {
            id,
            label,
            remote: Some(id) != self.participant,
        }
    }

    fn send(&mut self, frame: &Frame) {
        if self.closed.is_some() {
            return;
        }
        match frame::encode_frame(frame) {
            Ok(bytes) => {
                if self.outbox.len() + bytes.len() > SEND_BUFFER {
                    self.closed = Some(SLOW_CONSUMER.into());
                    return;
                }
                self.counters.bytes_out += bytes.len() as u64;
                self.outbox.extend_from_slice(&bytes);
                self.last_sent = self.step;
            }
            Err(error) => tracing::warn!(target: "regia_editor", "coedit: {error}"),
        }
    }

    /// Bytes to write to the socket (drained).
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outbox)
    }

    /// Bytes received from the host.
    pub fn receive(&mut self, bytes: &[u8]) {
        if self.closed.is_some() || bytes.is_empty() {
            return;
        }
        self.counters.bytes_in += bytes.len() as u64;
        self.last_heard = self.step;
        if let Err(error) = self.reader.push(bytes) {
            self.closed = Some(error.code.into());
        }
    }

    /// The transport closed (EOF or error): a partial frame is `collab_frame_too_large`.
    pub fn transport_closed(&mut self, code: &str) {
        if self.closed.is_none() {
            self.closed = Some(match self.reader.finish() {
                Err(error) => error.code.into(),
                Ok(()) => code.into(),
            });
        }
    }

    /// Builds and sends (or queues, while syncing) one edit request against this machine's
    /// revisions. Returns its id.
    pub fn submit(&mut self, method: &str, params: Value, affected: Vec<Guid>) -> RequestId {
        let request_id = RequestId::new_random();
        self.submit_with_id(request_id.clone(), method, params, affected);
        request_id
    }

    /// [`Self::submit`] with a caller-chosen id (deterministic tests, idempotent retries).
    pub fn submit_with_id(
        &mut self,
        request_id: RequestId,
        method: &str,
        params: Value,
        affected: Vec<Guid>,
    ) {
        let request = self.request(request_id, method, params, affected);
        self.submit_request(request);
    }

    /// Builds a request without sending it.
    #[must_use]
    pub fn request(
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
            participant: self.participant.unwrap_or(0),
            document: self.document.clone(),
            base: Base {
                level: self.level_revision,
                entities,
            },
            affected,
            method: method.into(),
            params,
        }
    }

    /// Sends one local edit packaged as several requests, in apply order. Each request after the
    /// first is built against the revisions the earlier ones leave once committed in order: every
    /// affected entity and a spawned entity one higher, the level one higher after a structural
    /// request (the host's commit bookkeeping). A package that edits one entity twice is then not
    /// stale against itself; another edit committed in between makes the rest stale, as it would
    /// any request built before it.
    pub fn submit_package(&mut self, package: Vec<(&str, Value, EditCommand)>) {
        let mut bumps: BTreeMap<Guid, u64> = BTreeMap::new();
        let mut level = 0;
        for (method, params, command) in package {
            let mut request = self.request(RequestId::new_random(), method, params, command.touched());
            request.base.level += level;
            for (guid, revision) in &mut request.base.entities {
                *revision += bumps.get(guid).copied().unwrap_or(0);
            }
            let spawned = match &command {
                EditCommand::Spawn { guid, .. } => Some(*guid),
                _ => None,
            };
            for guid in request.affected.iter().copied().chain(spawned) {
                *bumps.entry(guid).or_default() += 1;
            }
            if command.structural() {
                level += 1;
            }
            self.submit_request(request);
        }
    }

    /// Sends a prepared request as is (or queues it while syncing). Edits made before `welcome`
    /// or during a resync wait and go out once the client has caught up (§ 6.6).
    pub fn submit_request(&mut self, request: RequestFrame) {
        if self.syncing || self.participant.is_none() {
            let queued_entities = request
                .base
                .entities
                .keys()
                .map(|g| (*g, self.revisions.get(g).copied().unwrap_or(0)))
                .collect();
            self.queued.push_back(QueuedRequest {
                request,
                queued_level: self.level_revision,
                queued_entities,
            });
        } else {
            self.counters.requests += 1;
            self.send(&Frame::Request(request));
        }
    }

    /// Forces the gap/resync path (`editor.collab_resync`): replay after the last applied commit.
    pub fn force_resync(&mut self) {
        if self.participant.is_some() {
            self.request_resync(self.applied);
        }
    }

    /// This machine's world changed outside the edit channel (a local UI edit, an undo or redo, a
    /// method that does not replicate): the participant is not the committer, so the change is put
    /// back by rebuilding the world from the host's snapshot (§ 6.6), never sent. Edits made through
    /// the channel are unaffected; requests queued meanwhile go out after the snapshot.
    pub fn revert_local_edits(&mut self) {
        if self.participant.is_some() && self.closed.is_none() {
            self.counters.reverted_local_edits += 1;
            self.stash.clear();
            self.request_resync(0);
        }
    }

    fn request_resync(&mut self, after: u64) {
        self.syncing = true;
        self.awaiting_snapshot = after == 0;
        self.counters.resyncs += 1;
        self.send(&Frame::ResyncRequest { after });
    }

    /// One pump step: applies received frames in order, closes on silence, sends keepalives and
    /// queued requests.
    pub fn pump(&mut self, step: u64, world: &mut dyn EditWorld) {
        let _span = tracing::info_span!(target: "regia_editor", "coedit::pump", role = "client").entered();
        self.step = step;
        for _ in 0..super::FRAMES_PER_STEP {
            if self.closed.is_some() {
                return;
            }
            match self.reader.next_frame() {
                Ok(Some(frame)) => self.handle(frame, world),
                Ok(None) => break,
                Err(error) => {
                    self.closed = Some(error.code.into());
                    return;
                }
            }
        }
        if self.closed.is_some() {
            return;
        }
        if step.saturating_sub(self.last_heard) >= SILENCE_STEPS {
            self.closed = Some(TIMEOUT.into());
            return;
        }
        if !self.syncing && self.participant.is_some() {
            while let Some(queued) = self.queued.pop_front() {
                let mut request = queued.request;
                // Built before the binding or the catch-up: stamp the bound id and epoch now.
                request.participant = self.participant.unwrap_or(0);
                request.epoch = self.epoch;
                if request.document.project.is_empty() && request.document.level.is_empty() {
                    request.document = self.document.clone();
                }
                self.counters.requests += 1;
                self.send(&Frame::Request(request));
            }
        }
        if step.saturating_sub(self.last_sent) >= KEEPALIVE_STEPS {
            self.send(&Frame::Keepalive {});
        }
    }

    fn protocol_error(&mut self, message: &str) {
        tracing::warn!(target: "regia_editor", "coedit: {message}");
        self.closed = Some(SCHEMA_MISMATCH.into());
    }

    fn handle(&mut self, frame: Frame, world: &mut dyn EditWorld) {
        match frame {
            Frame::Welcome {
                epoch,
                participant,
                seq,
                scope,
                document,
                ..
            } => {
                if self.participant.is_some() {
                    return self.protocol_error("a second welcome");
                }
                self.epoch = epoch;
                self.participant = Some(participant);
                self.scope = scope;
                if epoch != self.hello_epoch || self.applied > seq {
                    // The host follows this welcome with a snapshot (§ 4.2 host rule). Keep the
                    // currently loaded document until the snapshot replaces the world so edits
                    // queued before `restore` carry the document they were built against.
                    self.syncing = true;
                    self.awaiting_snapshot = true;
                } else {
                    self.document = document;
                    if seq > self.applied {
                        self.request_resync(self.applied);
                    } else {
                        self.syncing = false;
                    }
                }
            }
            Frame::Result(result) => match result.request_id.clone() {
                None => {
                    // A channel-level refusal (a refused hello): no welcome follows; close.
                    self.closed = Some(result.code.clone().unwrap_or_else(|| SCHEMA_MISMATCH.into()));
                }
                Some(id) => {
                    if self.results.insert(id.clone(), result).is_none() {
                        self.result_order.push_back(id);
                        while self.result_order.len() > KEPT_RESULTS {
                            if let Some(old) = self.result_order.pop_front() {
                                self.results.remove(&old);
                            }
                        }
                    }
                }
            },
            Frame::Commit(commit) => self.on_commit(commit, world),
            Frame::ResyncReplay { epoch, commits, last } => {
                if epoch != self.epoch {
                    return self.protocol_error("replay from another epoch");
                }
                for commit in commits {
                    self.stash_commit(commit);
                }
                if last {
                    self.drain(world);
                }
            }
            Frame::Snapshot {
                epoch,
                seq,
                part,
                parts,
                data,
            } => self.on_snapshot_part(epoch, seq, part, parts, data, world),
            Frame::Scope {
                participant,
                capabilities,
            } => {
                if Some(participant) == self.participant {
                    self.scope = capabilities;
                }
            }
            Frame::Lease {
                entity,
                path,
                holder,
                action,
                ttl_steps,
                gesture,
            } => {
                let key = match (entity, path) {
                    (Some(guid), None) => super::leases::LeaseKey::Entity(guid),
                    (None, Some(path)) => super::leases::LeaseKey::Path(path),
                    _ => return self.protocol_error("invalid lease key"),
                };
                self.holds.mirror(
                    key,
                    (action == frame::LeaseAction::Grant).then(|| super::leases::Lease {
                        holder,
                        granted: self.step,
                        expires: self.step.saturating_add(ttl_steps.unwrap_or(0)),
                        gesture,
                    }),
                );
            }
            Frame::AssetManifest { counter, rows } => {
                self.manifest_counter = counter;
                self.manifest = rows;
            }
            Frame::AssetAck { manifest_counter, .. } => self.manifest_counter = manifest_counter,
            Frame::AssetChunk { .. } => {}
            Frame::Keepalive {} => {}
            other => self.protocol_error(&format!("a host does not send {}", other.kind())),
        }
    }

    fn stash_commit(&mut self, commit: CommitFrame) {
        if commit.seq > self.applied {
            if self.stash.len() >= REPLAY_COMMITS && !self.stash.contains_key(&commit.seq) {
                // Too far behind to hold the gap: drop it and rebuild from a snapshot.
                self.stash.clear();
                self.request_resync(0);
                return;
            }
            self.stash.insert(commit.seq, commit);
        }
    }

    fn on_commit(&mut self, commit: CommitFrame, world: &mut dyn EditWorld) {
        if commit.epoch != self.epoch {
            return self.protocol_error("commit from another epoch");
        }
        if commit.seq <= self.applied {
            return;
        }
        let gap = commit.seq != self.applied + 1;
        self.stash_commit(commit);
        if self.syncing {
            return;
        }
        if gap {
            // A missing sequence: pause, keep presence running, ask for everything after ours.
            self.request_resync(self.applied);
            return;
        }
        self.drain(world);
    }

    /// Applies stashed commits in order while they are contiguous; leaves `syncing` when the
    /// stash is empty, asks again when a gap remains.
    fn drain(&mut self, world: &mut dyn EditWorld) {
        if self.awaiting_snapshot {
            return;
        }
        while let Some(commit) = self.stash.remove(&(self.applied + 1)) {
            if !self.apply_commit(&commit, world) {
                return;
            }
        }
        self.stash.retain(|seq, _| *seq > self.applied);
        if self.stash.is_empty() {
            self.syncing = false;
        } else {
            self.request_resync(self.applied);
        }
    }

    fn apply_commit(&mut self, commit: &CommitFrame, world: &mut dyn EditWorld) -> bool {
        let _span = tracing::info_span!(target: "regia_editor", "coedit::apply", seq = commit.seq).entered();
        let author = self.author(commit.author);
        if let Err(refusal) = world.apply_committed(commit, &author) {
            // The world diverged from the host's: rebuild from a snapshot.
            tracing::warn!(target: "regia_editor", "coedit: commit {} did not apply: {}", commit.seq, refusal.message);
            self.stash.clear();
            self.request_resync(0);
            return false;
        }
        self.applied = commit.seq;
        self.revisions
            .extend(commit.revisions.iter().map(|(g, r)| (*g, *r)));
        self.level_revision = commit.level_revision;
        self.counters.commits += 1;
        if Some(commit.author) == self.participant {
            self.own.record(commit);
        }
        self.log.push_back(LogRow {
            seq: commit.seq,
            author: commit.author,
            method: commit.command_method().into(),
            affected: commit.affected.clone(),
            outcome: "committed".into(),
            undo_of: commit.undo_of.as_ref().map(|id| id.as_str().to_owned()),
        });
        while self.log.len() > LOG_ROWS {
            self.log.pop_front();
        }
        true
    }

    fn on_snapshot_part(
        &mut self,
        epoch: u64,
        seq: u64,
        part: u32,
        parts: u32,
        data: String,
        world: &mut dyn EditWorld,
    ) {
        if epoch != self.epoch || parts == 0 || part >= parts {
            return self.protocol_error("snapshot part out of range");
        }
        if part == 0 {
            self.snapshot_parts.clear();
            self.snapshot_head = Some((seq, parts));
        }
        if self.snapshot_head != Some((seq, parts)) || self.snapshot_parts.len() != part as usize {
            return self.protocol_error("snapshot parts out of order");
        }
        self.snapshot_parts.push(data);
        if self.snapshot_parts.len() < parts as usize {
            return;
        }
        let text: String = std::mem::take(&mut self.snapshot_parts).concat();
        self.snapshot_head = None;
        let body: SnapshotBody = match serde_json::from_str(&text) {
            Ok(body) => body,
            Err(error) => return self.protocol_error(&format!("snapshot body: {error}")),
        };
        if let Err(refusal) = world.restore(&body.scene, &body.document) {
            tracing::warn!(target: "regia_editor", "coedit: snapshot did not load: {}", refusal.message);
            return self.protocol_error("snapshot did not load");
        }
        self.document = body.document;
        self.applied = body.seq;
        self.revisions = body.revisions;
        self.level_revision = body.level_revision;
        self.own = Default::default();
        self.counters.snapshots += 1;
        self.awaiting_snapshot = false;
        self.rebase_queued_after_snapshot();
        self.drain(world);
    }

    /// Reconciles requests queued before a snapshot with the restored world: drops requests built
    /// for a different document, and rebases same-document requests onto the post-snapshot
    /// revisions while preserving intra-package revision bumps.
    fn rebase_queued_after_snapshot(&mut self) {
        let mut kept = VecDeque::with_capacity(self.queued.len());
        while let Some(mut item) = self.queued.pop_front() {
            let doc_unset =
                item.request.document.project.is_empty() && item.request.document.level.is_empty();
            if !doc_unset && item.request.document != self.document {
                continue;
            }
            item.request.document = self.document.clone();
            if let Some(delta) = item.request.base.level.checked_sub(item.queued_level) {
                item.request.base.level = self.level_revision.saturating_add(delta);
            }
            item.queued_level = self.level_revision;
            for (guid, revision) in &mut item.request.base.entities {
                let queued = item.queued_entities.get(guid).copied().unwrap_or(0);
                let current = self.revisions.get(guid).copied().unwrap_or(0);
                if let Some(delta) = revision.checked_sub(queued) {
                    *revision = current.saturating_add(delta);
                }
                item.queued_entities.insert(*guid, current);
            }
            kept.push_back(item);
        }
        self.queued = kept;
    }
}

impl CommitFrame {
    /// The method name of the committed command, for the session log.
    #[must_use]
    pub fn command_method(&self) -> &'static str {
        use super::frame::EditCommand;
        match self.command {
            EditCommand::Subtrees { ref copies, .. } if !copies.is_empty() => "editor.duplicate",
            EditCommand::Subtrees { .. } => "editor.restore",
            EditCommand::Spawn { .. } => "editor.spawn",
            EditCommand::SetProperty { .. } => "editor.set_property",
            EditCommand::Delete { .. } => "editor.delete",
            EditCommand::Reparent { .. } => "editor.reparent",
            EditCommand::AddComponent { .. } => "editor.add_component",
            EditCommand::RemoveComponent { .. } => "editor.remove_component",
        }
    }
}
