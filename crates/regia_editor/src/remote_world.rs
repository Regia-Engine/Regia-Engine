// SPDX-License-Identifier: MPL-2.0
//! The Outliner and Inspector on a running game outside the editor (`docs/specs/19-editor.md` § 4,
//! addendum § 15.5, ADR-7833, `book/agents/live-edit.md`).
//!
//! Both panels carry a **source switch**: *Edit* (the edit world), *Play* (the in-process play
//! world, while play runs) and one entry per connected runtime: a standalone launch
//! (`editor.launch`, which gives the game its own agent directory), each separate-process PIE child
//! (`PieProcesses::agent_dir`) and any agent directory attached through [`attach`]. A runtime is
//! reached through its own agent server with `regia_agent`'s client, the way the Profiler's process
//! source is: the endpoint and token are read from the agent directory, and only a loopback
//! endpoint is ever dialled.
//!
//! With a runtime selected:
//!
//! - the **Outliner** lists the runtime's entities from `scene.query_entities`, one page of
//!   [`PAGE`] rows at a time (`More` asks for the next page), read again at most every
//!   [`REFRESH_INTERVAL`] while the panel is drawn. The rows form a **tree** by the `parent` each
//!   listed row carries (a child whose parent is not on the listed pages shows at the root). The
//!   rows are keyboard rows ([`crate::canvas_keys::list_rows`]): Up/Down move, Enter or Space
//!   selects, Ctrl+Enter or Ctrl+click adds to the selection, Left hides a row's children (or
//!   moves to its parent), Right shows them; *Show or hide children* does the same for the
//!   selected row. Which rows are collapsed is kept per source for the editor session.
//! - the **Inspector** reads each selected entity with `scene.get_entity` and shows its components'
//!   fields: numbers, switches, text and, for a field of an enum type, a choice of its unit variants.
//!   The editor takes the type from its own registry when it knows it, else from the runtime's
//!   `types.describe` schema (read once per component type, KI-ED-007), so a game type the editor
//!   never loaded is a choice too. A text field with an asset filter (`@AssetFilter`) has a picker
//!   over the project's matching assets next to it; the path is still plain text. An edit sets the
//!   whole component through one `scene.apply_edits` transaction, on every selected entity that has
//!   the component (a multi-select edit applies to all), and reads the result back. A gesture is one
//!   transaction: a number dragged over many frames, or text typed into a field, is sent once, when
//!   the drag ends or the field is left (Enter or Tab); the panel shows the value meanwhile.
//! - a banner says that changes are not saved: the runtime's world is not the level on disk.
//!
//! Remote calls never run on the editor thread: each connection has its own thread that dials the
//! runtime and runs the calls in order, fed by a queue of at most [`QUEUE_DEPTH`] jobs. The panels
//! queue a read or an edit and draw what has come back; a full queue drops a read (the next frame
//! asks again) and keeps an edit for the next frame. The agent methods queue their call and wait
//! for its answer. A call has a [`CALL_TIMEOUT`] read timeout; a refused or dropped connection
//! shows as an error on the panel and is retried at the next read.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use regia_agent::client::{Client, ClientError};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_ecs::reflect::enums::VariantInfo;
use regia_ecs::reflect::{AppTypeRegistry, TypeInfo};
use serde_json::{Map, Value, json};

use crate::viewport_agent::Handler;

/// Rows of the remote Outliner per page (`scene.query_entities { limit }` grows by this much).
pub const PAGE: usize = 200;
/// The most pages the remote Outliner asks for (`PAGE * MAX_PAGES` rows).
pub const MAX_PAGES: usize = 50;
/// The most component types one read asks the runtime to describe (the rest follow on the next reads).
pub const MAX_DESCRIBE_PER_READ: usize = 16;
/// The shortest time between two reads of the remote tree while a panel shows it.
pub const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
/// The longest a remote call may take before it counts as failed.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// The most selected entities the Inspector reads and an edit writes.
pub const MAX_SELECTED: usize = 64;
/// The most jobs waiting for a connection's thread; a panel read past it is dropped, an edit waits.
pub const QUEUE_DEPTH: usize = 8;
/// The longest an agent method waits for one queued call to come back (the jobs before it included).
pub const WAIT_LIMIT: Duration = Duration::from_secs(30);

/// The source id of the edit world.
pub const EDIT: &str = "edit";
/// The source id of the in-process play world.
pub const PLAY: &str = "play";
/// The source id of the game an Android launch runs on a device (ADR-8472).
pub const DEVICE: &str = "device";

/// The protocol's error codes (lowercase ascii, listed on `book/agents/live-edit.md`).
pub mod codes {
    /// The named source is not listed by `editor.remote_sources`.
    pub const NO_SOURCE: &str = "remote_no_source";
    /// The runtime could not be reached (no endpoint yet, refused, dropped or timed out).
    pub const NOT_CONNECTED: &str = "remote_not_connected";
    /// The runtime refused a call (its own error is in the message).
    pub const CALL_FAILED: &str = "remote_call_failed";
    /// `editor.remote_set` without a remote source selected, or with nothing selected there.
    pub const NO_SELECTION: &str = "remote_no_selection";
    /// The field path does not name a field of the component's value.
    pub const BAD_PATH: &str = "remote_bad_path";

    /// Every code, for the book page and its test.
    pub const ALL: &[&str] = &[NO_SOURCE, NOT_CONNECTED, CALL_FAILED, NO_SELECTION, BAD_PATH];
}

fn error(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/live-edit.md")
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// A connection to a runtime's agent server: one JSON-RPC call at a time.
pub trait RemoteTransport: Send {
    /// Calls `method` and returns its result, or the runtime's (or the connection's) error text.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Connection`] when the connection failed or timed out (the caller reconnects),
    /// [`RemoteError::Refused`] when the runtime answered with an error.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RemoteError>;
}

/// Why a remote call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteError {
    /// The connection failed, dropped or timed out.
    Connection(String),
    /// The runtime answered with an error.
    Refused(String),
}

impl RemoteError {
    /// The protocol error of this failure.
    #[must_use]
    pub fn rpc(&self) -> RpcError {
        match self {
            Self::Connection(text) => error(codes::NOT_CONNECTED, text.clone()),
            Self::Refused(text) => error(codes::CALL_FAILED, text.clone()),
        }
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection(text) => write!(f, "not connected: {text}"),
            Self::Refused(text) => write!(f, "the runtime refused: {text}"),
        }
    }
}

/// A runtime reached through `regia_agent`'s client.
pub struct AgentTransport(Client);

impl RemoteTransport for AgentTransport {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RemoteError> {
        self.0.call(method, params).map_err(|err| match err {
            ended if crate::launch_grant::grant_ended(&ended) => RemoteError::Connection(ended.to_string()),
            ClientError::Rpc(rpc) => RemoteError::Refused(format!("{} ({})", rpc.message, rpc.code)),
            other => RemoteError::Connection(other.to_string()),
        })
    }
}

/// Connects to the runtime advertised in agent directory `dir` (`endpoint.json` + `token`), with a
/// [`CALL_TIMEOUT`] read timeout. A game this editor started is reached with its run grant.
///
/// # Errors
///
/// [`RemoteError::Connection`] when the directory has no endpoint yet or the connection fails
/// (the client refuses any endpoint that is not loopback).
pub fn connect_agent_dir(dir: &std::path::Path) -> Result<AgentTransport, RemoteError> {
    let mut client = crate::launch_grant::connect(dir).map_err(RemoteError::Connection)?;
    client
        .set_read_timeout(Some(CALL_TIMEOUT))
        .map_err(|e| RemoteError::Connection(e.to_string()))?;
    Ok(AgentTransport(client))
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

/// One entry of the source switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSource {
    /// Stable id (`edit`, `play`, `launch`, `device`, `pie-server`, `pie-client-<k>`, `attached-<n>`).
    pub id: String,
    /// What the switch shows.
    pub label: String,
    /// `edit`, `play`, `launch`, `device`, `pie_process` or `attached`.
    pub kind: &'static str,
    /// The runtime's agent directory (remote sources only).
    pub dir: Option<PathBuf>,
}

impl RemoteSource {
    /// Whether the source is a runtime outside the editor.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.dir.is_some()
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "kind": self.kind,
            "remote": self.is_remote(),
            "agent_dir": self.dir.as_ref().map(|d| d.display().to_string()),
        })
    }
}

/// One row of the remote Outliner.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteRow {
    /// The runtime's entity id (`Entity::to_bits`).
    pub entity: u64,
    /// Its name, when it has one.
    pub name: Option<String>,
    /// Its kind, when it has one.
    pub kind: Option<String>,
    /// Its parent's entity id, when it has one (`scene.query_entities` names it).
    pub parent: Option<u64>,
}

impl RemoteRow {
    /// The row's text: the name, else `Entity <id>`, with the kind after it.
    #[must_use]
    pub fn label(&self) -> String {
        let name = self
            .name
            .clone()
            .unwrap_or_else(|| format!("Entity {}", self.entity));
        match &self.kind {
            Some(kind) => format!("{name} ({kind})"),
            None => name,
        }
    }
}

// ---------------------------------------------------------------------------
// The connection's thread
// ---------------------------------------------------------------------------

/// What a job answers (downcast by whoever queued it).
pub type Answer = Box<dyn Any + Send + Sync>;

/// A unit of work for a connection's thread: it runs against the connection and answers anything.
pub type Job = Box<dyn FnOnce(&mut dyn RemoteTransport) -> Answer + Send>;

/// What a queued job was for, so its answer reaches the right state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// A read of the tree and the selected entities (the panels').
    Refresh,
    /// An Inspector edit (one transaction) and the read after it.
    Edit,
    /// A live link pass (`crate::live_link`).
    Link,
    /// A call an agent method waits for.
    Call,
    /// A read of a branch for the branch actions ([`crate::remote_branch`]).
    Branch,
}

/// A finished job.
pub struct Finished {
    pub(crate) ticket: u64,
    /// What the job was for.
    pub kind: JobKind,
    /// The job's answer.
    pub out: Answer,
}

struct Queued {
    ticket: u64,
    kind: JobKind,
    job: Job,
}

/// Why a job was not queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    /// [`QUEUE_DEPTH`] jobs are waiting already.
    Full,
    /// No runtime source is selected, or its thread is gone.
    Closed(RemoteError),
}

/// A transport the thread hands to a job: marks a dropped connection, and stands in (failing every
/// call) while the runtime cannot be reached.
struct Tracked<'t> {
    inner: Option<&'t mut dyn RemoteTransport>,
    unreachable: Option<RemoteError>,
    lost: bool,
}

impl RemoteTransport for Tracked<'_> {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RemoteError> {
        let Some(inner) = self.inner.as_deref_mut() else {
            return Err(self
                .unreachable
                .clone()
                .unwrap_or_else(|| RemoteError::Connection("no connection".into())));
        };
        let result = inner.call(method, params);
        if matches!(result, Err(RemoteError::Connection(_))) {
            self.lost = true;
        }
        result
    }
}

/// One runtime's connection: a thread that owns the transport and runs queued jobs in order.
pub(crate) struct Worker {
    source: String,
    jobs: SyncSender<Queued>,
    /// Behind a lock only so the resource is `Sync`; only the editor thread takes from it.
    done: Mutex<Receiver<Finished>>,
    connected: Arc<AtomicBool>,
    next: u64,
}

impl Worker {
    /// Starts the thread for `source`: it dials `dir` (again after a dropped connection) unless a
    /// `preset` transport is given.
    pub(crate) fn start(
        source: &str,
        dir: Option<PathBuf>,
        preset: Option<Box<dyn RemoteTransport>>,
    ) -> Self {
        let (jobs, queue) = mpsc::sync_channel::<Queued>(QUEUE_DEPTH);
        let (answers, done) = mpsc::channel::<Finished>();
        let connected = Arc::new(AtomicBool::new(preset.is_some()));
        let flag = connected.clone();
        let started = std::thread::Builder::new()
            .name(format!("regia-remote-{source}"))
            .spawn(move || {
                let mut transport = preset;
                while let Ok(Queued { ticket, kind, job }) = queue.recv() {
                    let _span = tracing::debug_span!(target: "regia_editor", "remote_job", ?kind).entered();
                    let mut unreachable = None;
                    if transport.is_none()
                        && let Some(dir) = &dir
                    {
                        match connect_agent_dir(dir) {
                            Ok(dialled) => transport = Some(Box::new(dialled)),
                            Err(err) => unreachable = Some(err),
                        }
                    }
                    let mut tracked = Tracked {
                        inner: transport.as_deref_mut().map(|t| t as &mut dyn RemoteTransport),
                        unreachable,
                        lost: false,
                    };
                    let out = job(&mut tracked);
                    // A dropped connection is dialled again for the next job (a preset one is kept).
                    if tracked.lost && dir.is_some() {
                        transport = None;
                    }
                    flag.store(transport.is_some(), Ordering::Relaxed);
                    if answers.send(Finished { ticket, kind, out }).is_err() {
                        break;
                    }
                }
            });
        if let Err(err) = started {
            tracing::warn!(target: "regia_editor", "remote connection thread: {err}");
        }
        Self {
            source: source.to_owned(),
            jobs,
            done: Mutex::new(done),
            connected,
            next: 0,
        }
    }

    /// Queues `job` without waiting and answers its ticket.
    ///
    /// # Errors
    ///
    /// [`QueueError::Full`] when [`QUEUE_DEPTH`] jobs wait already, [`QueueError::Closed`] when the
    /// thread is gone.
    pub(crate) fn queue(&mut self, kind: JobKind, job: Job) -> Result<u64, QueueError> {
        let ticket = self.next;
        match self.jobs.try_send(Queued { ticket, kind, job }) {
            Ok(()) => {
                self.next += 1;
                Ok(ticket)
            }
            Err(TrySendError::Full(_)) => Err(QueueError::Full),
            Err(TrySendError::Disconnected(_)) => Err(QueueError::Closed(RemoteError::Connection(
                "the connection's thread stopped".into(),
            ))),
        }
    }

    /// The next answer, waiting up to `timeout`.
    pub(crate) fn recv(&self, timeout: Duration) -> Result<Finished, RecvTimeoutError> {
        match self.done.lock() {
            Ok(done) => done.recv_timeout(timeout),
            Err(_) => Err(RecvTimeoutError::Disconnected),
        }
    }

    /// Every answer that came back, without waiting.
    pub(crate) fn drain(&self) -> Vec<Finished> {
        match self.done.lock() {
            Ok(done) => done.try_iter().collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// The remote Inspector's edit in progress: kept (and shown) while the gesture lasts, sent as one
/// transaction when it ends.
#[derive(Debug, Clone, PartialEq)]
struct PendingEdit {
    component: String,
    path: String,
    value: Value,
}

/// What a read of the runtime answered.
struct RefreshOut {
    /// The listed rows; `None` when the listing failed.
    rows: Option<Vec<RemoteRow>>,
    /// The entities the read asked for.
    asked: Vec<u64>,
    inspected: Vec<(u64, Map<String, Value>)>,
    /// Component short name → type path.
    types: Vec<(String, String)>,
    /// Type path → the runtime's `types.describe` schema (`Null`: it would not describe the type),
    /// for the component types read that no earlier read described.
    schemas: Vec<(String, Value)>,
    error: Option<String>,
}

/// What an edit answered: the transaction's result and the read after it.
struct EditOut {
    result: Result<Value, RemoteError>,
    read: RefreshOut,
}

/// Reads the tree (`limit` rows) and `selection`'s components through `transport`.
fn read_runtime(
    transport: &mut dyn RemoteTransport,
    limit: usize,
    selection: Vec<u64>,
    described: BTreeSet<String>,
) -> RefreshOut {
    let mut out = RefreshOut {
        rows: None,
        asked: selection.clone(),
        inspected: Vec::new(),
        types: Vec::new(),
        schemas: Vec::new(),
        error: None,
    };
    let rows = match transport.call("scene.query_entities", json!({ "limit": limit })) {
        Ok(answer) => rows_of(&answer),
        Err(err) => {
            out.error = Some(err.to_string());
            return out;
        }
    };
    let alive: BTreeSet<u64> = rows.iter().map(|r| r.entity).collect();
    out.rows = Some(rows);
    // A selected entity past the listed pages is still read (its own `get_entity` says if it is gone).
    for entity in selection {
        match transport.call("scene.get_entity", json!({ "entity": entity })) {
            Ok(answer) => {
                let mut components = Map::new();
                if let Some(listed) = answer.get("components").and_then(Value::as_object) {
                    for (name, entry) in listed {
                        if let Some(path) = entry.get("type").and_then(Value::as_str) {
                            out.types.push((name.clone(), path.to_owned()));
                        }
                        if let Some(value) = entry.get("value") {
                            components.insert(name.clone(), value.clone());
                        }
                    }
                }
                out.inspected.push((entity, components));
            }
            Err(RemoteError::Refused(_)) if !alive.contains(&entity) => {}
            Err(err) => out.error = Some(err.to_string()),
        }
    }
    // The shape of each component type read for the first time: the runtime's own enums and asset
    // filters, for a type the editor never loaded (KI-ED-007). One call per type per connection.
    let wanted: BTreeSet<&String> = out
        .types
        .iter()
        .map(|(_, path)| path)
        .filter(|path| !described.contains(*path))
        .collect();
    for path in wanted.into_iter().take(MAX_DESCRIBE_PER_READ) {
        let schema = match transport.call("types.describe", json!({ "type": path })) {
            Ok(answer) => answer.get("schema").cloned().unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        out.schemas.push((path.clone(), schema));
    }
    out
}

/// The source switch and the remote view's state (an edit-world resource).
#[derive(Resource, Default)]
pub struct RemoteWorld {
    /// The selected source id; empty means automatic (the play world while play runs, else the
    /// edit world).
    selected: String,
    /// Agent directories attached by [`attach`]: `(label, dir)`.
    attached: Vec<(String, PathBuf)>,
    worker: Option<Worker>,
    /// Answers taken off the queue while waiting for another, not handled yet.
    stash: Vec<Finished>,
    /// Live link answers, for `crate::live_link::pump`.
    link_answers: Vec<Answer>,
    /// Branch reads, for [`crate::remote_branch`].
    branch_answers: Vec<Answer>,
    /// The panel read in flight.
    refreshing: Option<u64>,
    /// Edits in flight: a read queued before one of them is not shown over its result.
    edits: BTreeSet<u64>,
    /// The remote tree as last read.
    pub rows: Vec<RemoteRow>,
    /// Pages of the tree asked for (at least 1).
    pages: usize,
    /// The selected remote entities.
    pub selection: Vec<u64>,
    /// The selected entities' components as last read: `(entity, { short name: value })`.
    pub inspected: Vec<(u64, Map<String, Value>)>,
    /// Component short name → type path, as the runtime last named them.
    types: HashMap<String, String>,
    /// Type path → the runtime's `types.describe` schema of it (`Null`: not described), per
    /// connection (KI-ED-007).
    schemas: HashMap<String, Value>,
    /// The last connection or call error.
    pub error: Option<String>,
    last_refresh: Option<Instant>,
    refreshed_frame: Option<u64>,
    keys: crate::canvas_keys::ListKeys,
    /// The Inspector's edit in progress (one transaction per gesture).
    pending: Option<PendingEdit>,
    /// The collapsed rows of each source (its id → entity ids), kept for the editor session.
    collapsed: HashMap<String, BTreeSet<u64>>,
    /// Counts the connection threads started (a job of an older one never answers).
    generation: u64,
    /// The egui frame whose Outliner click (More, a row Activate) already acted: a repeated pass of
    /// the frame must not ask for a second page or toggle a Ctrl pick back.
    outliner_frame: Option<u64>,
}

impl std::fmt::Debug for RemoteWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteWorld")
            .field("selected", &self.selected)
            .field("rows", &self.rows.len())
            .field("selection", &self.selection)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl RemoteWorld {
    /// The selected source id as set (empty: automatic).
    #[must_use]
    pub fn selected(&self) -> &str {
        &self.selected
    }

    /// Whether a connection to the selected runtime is open.
    #[must_use]
    pub fn connected(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| w.source == self.selected && w.connected.load(Ordering::Relaxed))
    }

    /// The collapsed rows of the selected source.
    #[must_use]
    pub fn collapsed(&self) -> BTreeSet<u64> {
        self.collapsed.get(&self.selected).cloned().unwrap_or_default()
    }

    /// Hides (`collapse`) or shows the children of `entity` in the selected source's tree.
    pub fn set_collapsed(&mut self, entity: u64, collapse: bool) {
        let set = self.collapsed.entry(self.selected.clone()).or_default();
        if collapse {
            set.insert(entity);
        } else {
            set.remove(&entity);
        }
    }

    /// The selected source's thread, started (dialling `dir`) when there is none for it.
    fn worker(&mut self, dir: Option<&Path>) -> &mut Worker {
        let stale = self.worker.as_ref().is_none_or(|w| w.source != self.selected);
        if stale {
            self.generation += 1;
            self.worker = None;
            self.stash.clear();
            self.link_answers.clear();
            self.branch_answers.clear();
            self.refreshing = None;
            self.edits.clear();
        }
        let selected = &self.selected;
        self.worker
            .get_or_insert_with(|| Worker::start(selected, dir.map(Path::to_path_buf), None))
    }

    /// Queues `job` for the selected runtime at agent directory `dir` without waiting; answers its
    /// ticket.
    ///
    /// # Errors
    ///
    /// [`QueueError::Full`] when [`QUEUE_DEPTH`] jobs wait already, [`QueueError::Closed`] when the
    /// connection's thread is gone (the next job starts a new one).
    pub fn try_queue(&mut self, dir: &Path, kind: JobKind, job: Job) -> Result<u64, QueueError> {
        let worker = self.worker(Some(dir));
        let ticket = worker.next;
        match worker.jobs.try_send(Queued { ticket, kind, job }) {
            Ok(()) => {
                worker.next += 1;
                Ok(ticket)
            }
            Err(TrySendError::Full(_)) => Err(QueueError::Full),
            Err(TrySendError::Disconnected(_)) => {
                self.worker = None;
                Err(QueueError::Closed(RemoteError::Connection(
                    "the connection's thread stopped".into(),
                )))
            }
        }
    }

    /// Queues `job` (waiting for room in the queue) and waits for its answer; answers that come back
    /// meanwhile are kept for [`Self::poll`].
    pub(crate) fn queue_and_wait(
        &mut self,
        dir: &Path,
        kind: JobKind,
        job: Job,
    ) -> Result<Answer, RemoteError> {
        let gone = || RemoteError::Connection("the connection's thread stopped".into());
        let worker = self.worker(Some(dir));
        let ticket = worker.next;
        worker.next += 1;
        if worker.jobs.send(Queued { ticket, kind, job }).is_err() {
            self.worker = None;
            return Err(gone());
        }
        loop {
            let Some(worker) = self.worker.as_ref() else {
                return Err(gone());
            };
            match worker.recv(WAIT_LIMIT) {
                Ok(finished) if finished.ticket == ticket => return Ok(finished.out),
                Ok(other) => self.stash.push(other),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(RemoteError::Connection(format!(
                        "no answer within {} s",
                        WAIT_LIMIT.as_secs()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.worker = None;
                    return Err(gone());
                }
            }
        }
    }

    /// Takes the answers that came back, without waiting: reads and edits update the view, live
    /// link answers are kept for [`Self::take_link_answers`].
    pub fn poll(&mut self) {
        let mut finished = std::mem::take(&mut self.stash);
        if let Some(worker) = self.worker.as_ref() {
            finished.extend(worker.drain());
        }
        for done in finished {
            self.absorb(done);
        }
    }

    fn absorb(&mut self, done: Finished) {
        match done.kind {
            JobKind::Refresh => {
                if self.refreshing == Some(done.ticket) {
                    self.refreshing = None;
                }
                if let Ok(read) = done.out.downcast::<RefreshOut>() {
                    // A read queued before an edit still in flight would show the old values.
                    let stale = self.edits.iter().any(|edit| *edit > done.ticket);
                    self.take_read(*read, stale);
                }
            }
            JobKind::Edit => {
                self.edits.remove(&done.ticket);
                if let Ok(edit) = done.out.downcast::<EditOut>() {
                    let EditOut { result, read } = *edit;
                    self.take_read(read, false);
                    if let Err(err) = result {
                        self.error = Some(err.to_string());
                    }
                }
            }
            JobKind::Link => self.link_answers.push(done.out),
            JobKind::Branch => self.branch_answers.push(done.out),
            JobKind::Call => {}
        }
    }

    /// Which connection thread is current: it changes whenever a new one starts.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Waits (up to [`WAIT_LIMIT`]) for the next answer of the connection's thread and takes it.
    /// Answers `false` when nothing came (no thread, or the wait ran out).
    pub fn wait_any(&mut self) -> bool {
        if !self.stash.is_empty() {
            self.poll();
            return true;
        }
        let Some(worker) = self.worker.as_ref() else {
            return false;
        };
        match worker.recv(WAIT_LIMIT) {
            Ok(done) => {
                self.absorb(done);
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => {
                self.worker = None;
                false
            }
        }
    }

    /// The live link answers that came back since the last call.
    pub fn take_link_answers(&mut self) -> Vec<Answer> {
        self.poll();
        std::mem::take(&mut self.link_answers)
    }

    /// The branch reads that came back since the last call.
    pub(crate) fn take_branch_answers(&mut self) -> Vec<Answer> {
        self.poll();
        std::mem::take(&mut self.branch_answers)
    }

    /// Whether a job of the selected source's connection is still out (queued or running).
    #[must_use]
    pub fn busy(&self) -> bool {
        self.refreshing.is_some() || !self.edits.is_empty()
    }

    /// Shows a read: the rows, and (unless `stale`) the selected entities' components.
    fn take_read(&mut self, read: RefreshOut, stale: bool) {
        let Some(rows) = read.rows else {
            self.error = read.error;
            return;
        };
        self.rows = rows;
        self.error = read.error;
        if stale {
            return;
        }
        let kept: BTreeSet<u64> = read.inspected.iter().map(|(e, _)| *e).collect();
        let asked: BTreeSet<u64> = read.asked.iter().copied().collect();
        // An entity selected after the read was queued is kept (the next read has it).
        self.selection.retain(|e| !asked.contains(e) || kept.contains(e));
        if self.selection.iter().any(|e| !asked.contains(e)) {
            self.last_refresh = None;
        }
        self.types.extend(read.types);
        self.schemas.extend(read.schemas);
        self.inspected = read
            .inspected
            .into_iter()
            .filter(|(e, _)| self.selection.contains(e))
            .collect();
        self.preview_pending();
    }

    /// Shows the pending edit's value over the last read (the field keeps it while the gesture
    /// lasts).
    fn preview_pending(&mut self) {
        let Some(pending) = self.pending.clone() else {
            return;
        };
        let steps = path_steps(&pending.path);
        for (_, components) in &mut self.inspected {
            if let Some(slot) = components
                .get_mut(&pending.component)
                .and_then(|value| field_mut(value, &steps))
            {
                *slot = pending.value.clone();
            }
        }
    }

    /// Calls `method` on the selected runtime at agent directory `dir` (connecting first when
    /// needed) on the connection's thread, and waits for the answer.
    ///
    /// # Errors
    ///
    /// The transport's [`RemoteError`].
    pub fn call_runtime(&mut self, dir: &Path, method: &str, params: Value) -> Result<Value, RemoteError> {
        let method = method.to_owned();
        let job: Job = Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
            Box::new(transport.call(&method, params))
        });
        let out = self.queue_and_wait(dir, JobKind::Call, job)?;
        match out.downcast::<Result<Value, RemoteError>>() {
            Ok(result) => *result,
            Err(_) => Err(RemoteError::Connection("a call answered the wrong type".into())),
        }
    }

    /// Uses `transport` for source `source` instead of dialling its agent directory (tests and
    /// hosts with their own transport). It runs on its own thread like a dialled connection.
    pub fn set_transport(&mut self, source: &str, transport: Box<dyn RemoteTransport>) {
        self.generation += 1;
        self.worker = Some(Worker::start(source, None, Some(transport)));
        self.stash.clear();
        self.link_answers.clear();
        self.branch_answers.clear();
        self.refreshing = None;
        self.edits.clear();
    }

    /// The edits that set field `path` of `component` to `value` on each inspected entity that has
    /// the component, with the component's name for `scene.apply_edits` (its type path when known).
    fn edits_for(&self, component: &str, path: &str, value: &Value) -> Result<Vec<Value>, RpcError> {
        let steps = path_steps(path);
        let name = self.types.get(component).map_or(component, String::as_str);
        let mut edits = Vec::new();
        for (entity, components) in &self.inspected {
            let Some(current) = components.get(component) else {
                continue;
            };
            let mut whole = current.clone();
            let Some(slot) = field_mut(&mut whole, &steps) else {
                return Err(error(
                    codes::BAD_PATH,
                    format!("`{path}` is not a field of {component}"),
                ));
            };
            *slot = value.clone();
            edits.push(json!({
                "op": "set_property", "entity": entity, "component": name, "value": whole,
            }));
        }
        if edits.is_empty() {
            return Err(error(
                codes::NO_SELECTION,
                format!("no selected remote entity has {component}"),
            ));
        }
        Ok(edits)
    }

    /// The job that applies `edits` in one transaction and reads the view back.
    fn edit_job(&self, edits: Vec<Value>) -> Job {
        let limit = self.pages.clamp(1, MAX_PAGES) * PAGE;
        let selection: Vec<u64> = self.selection.iter().copied().take(MAX_SELECTED).collect();
        let described: BTreeSet<String> = self.schemas.keys().cloned().collect();
        Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
            let result = transport.call("scene.apply_edits", json!({ "edits": edits }));
            let read = read_runtime(transport, limit, selection, described);
            Box::new(EditOut { result, read })
        })
    }

    /// The job that reads the view.
    fn read_job(&self) -> Job {
        let limit = self.pages.clamp(1, MAX_PAGES) * PAGE;
        let selection: Vec<u64> = self.selection.iter().copied().take(MAX_SELECTED).collect();
        let described: BTreeSet<String> = self.schemas.keys().cloned().collect();
        Box::new(move |transport: &mut dyn RemoteTransport| -> Answer {
            Box::new(read_runtime(transport, limit, selection, described))
        })
    }

    /// Sends the pending edit as one transaction, unless the queue is full (it waits for the next
    /// frame then).
    fn send_pending(&mut self, dir: &Path) {
        let Some(pending) = self.pending.clone() else {
            return;
        };
        let edits = match self.edits_for(&pending.component, &pending.path, &pending.value) {
            Ok(edits) => edits,
            Err(err) => {
                self.pending = None;
                self.error = Some(err.message);
                return;
            }
        };
        let job = self.edit_job(edits);
        match self.try_queue(dir, JobKind::Edit, job) {
            Ok(ticket) => {
                self.edits.insert(ticket);
                self.pending = None;
            }
            Err(QueueError::Full) => {}
            Err(QueueError::Closed(err)) => {
                self.pending = None;
                self.error = Some(err.to_string());
            }
        }
    }
}

/// Attaches the runtime advertised in agent directory `dir` as a source labelled `label`, and
/// answers its id (`attached-<n>`). Attaching the same directory again answers the existing id.
pub fn attach(world: &mut World, label: &str, dir: PathBuf) -> String {
    let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
    if let Some(index) = remote.attached.iter().position(|(_, d)| *d == dir) {
        return format!("attached-{index}");
    }
    remote.attached.push((label.to_owned(), dir));
    format!("attached-{}", remote.attached.len() - 1)
}

/// Every source the switch lists now: the edit world, the play world while play runs, the
/// running launch, the separate-process PIE children and the attached runtimes.
#[must_use]
pub fn sources(world: &World) -> Vec<RemoteSource> {
    let mut out = vec![RemoteSource {
        id: EDIT.into(),
        label: "Edit".into(),
        kind: "edit",
        dir: None,
    }];
    if playing(world) {
        out.push(RemoteSource {
            id: PLAY.into(),
            label: "Play".into(),
            kind: "play",
            dir: None,
        });
    }
    if let Some((id, dir)) = crate::launch::launch_agent_dir(world) {
        out.push(RemoteSource {
            id: "launch".into(),
            label: format!("Launched game {id}"),
            kind: "launch",
            dir: Some(dir),
        });
    }
    if let Some(processes) = world.get_resource::<crate::pie_process::PieProcesses>() {
        use crate::pie_process::ProcessRole;
        let mut roles = vec![ProcessRole::Server];
        let clients = processes
            .processes()
            .iter()
            .filter(|p| matches!(p.role, ProcessRole::Client(_)))
            .count();
        roles.extend((0..clients).map(|k| ProcessRole::Client(k as u32)));
        for role in roles {
            if let Some(dir) = processes.agent_dir(role) {
                out.push(RemoteSource {
                    id: process_source_id(role),
                    label: role.title(),
                    kind: "pie_process",
                    dir: Some(dir),
                });
            }
        }
    }
    // ADR-8472: the game an Android launch runs on a device, through its forwarded agent port.
    if let Some((id, serial, dir)) = crate::launch::device_agent_dir(world) {
        out.push(RemoteSource {
            id: DEVICE.into(),
            label: format!("Device game {id} ({serial})"),
            kind: "device",
            dir: Some(dir),
        });
    }
    if let Some(remote) = world.get_resource::<RemoteWorld>() {
        for (index, (label, dir)) in remote.attached.iter().enumerate() {
            out.push(RemoteSource {
                id: format!("attached-{index}"),
                label: label.clone(),
                kind: "attached",
                dir: Some(dir.clone()),
            });
        }
    }
    out
}

/// The source id of a separate-process PIE child (`pie-server`, `pie-client-<k>`).
#[must_use]
pub fn process_source_id(role: crate::pie_process::ProcessRole) -> String {
    match role {
        crate::pie_process::ProcessRole::Server => "pie-server".to_owned(),
        crate::pie_process::ProcessRole::Client(k) => format!("pie-client-{k}"),
    }
}

fn playing(world: &World) -> bool {
    world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|status| status.mode.is_some())
}

/// The source the panels show now: the selected one when it is still listed, else the play world
/// while play runs, else the edit world.
#[must_use]
pub fn current(world: &World) -> RemoteSource {
    let list = sources(world);
    let selected = world
        .get_resource::<RemoteWorld>()
        .map(|r| r.selected.clone())
        .unwrap_or_default();
    if let Some(found) = list.iter().find(|s| s.id == selected) {
        return found.clone();
    }
    let fallback = if playing(world) { PLAY } else { EDIT };
    list.into_iter()
        .find(|s| s.id == fallback)
        .unwrap_or(RemoteSource {
            id: EDIT.into(),
            label: "Edit".into(),
            kind: "edit",
            dir: None,
        })
}

/// Selects source `id` for both panels; a remote source is read at once.
///
/// # Errors
///
/// [`codes::NO_SOURCE`] when `id` is not listed.
pub fn select_source(world: &mut World, id: &str) -> Result<(), RpcError> {
    if !sources(world).iter().any(|s| s.id == id) {
        return Err(error(
            codes::NO_SOURCE,
            format!("no source `{id}` (see editor.remote_sources)"),
        ));
    }
    let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
    if remote.selected != id {
        remote.selected = id.to_owned();
        remote.worker = None;
        remote.stash.clear();
        remote.link_answers.clear();
        remote.branch_answers.clear();
        remote.refreshing = None;
        remote.edits.clear();
        remote.pending = None;
        remote.rows.clear();
        remote.selection.clear();
        remote.inspected.clear();
        remote.schemas.clear();
        remote.error = None;
        remote.pages = 1;
        remote.last_refresh = None;
    }
    Ok(())
}

/// Reads the selected runtime's tree and the selected entities' components, and waits for the
/// answer (the agent methods' path; the panels queue reads instead, see [`refresh_async`]). Does
/// nothing for the edit or play source. With `force` false it reads at most every
/// [`REFRESH_INTERVAL`].
pub fn refresh(world: &mut World, force: bool) {
    let source = current(world);
    let Some(dir) = source.dir else {
        return;
    };
    let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
    if !force
        && remote
            .last_refresh
            .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
    {
        return;
    }
    let _span = tracing::debug_span!(target: "regia_editor", "remote_world_refresh").entered();
    remote.last_refresh = Some(Instant::now());
    let job = remote.read_job();
    match remote.queue_and_wait(&dir, JobKind::Refresh, job) {
        Ok(out) => {
            // Answers queued before this read (an edit) are shown first.
            remote.poll();
            if let Ok(read) = out.downcast::<RefreshOut>() {
                remote.take_read(*read, false);
            }
        }
        Err(err) => remote.error = Some(err.to_string()),
    }
}

/// The panels' read: takes the answers that came back and, at most every [`REFRESH_INTERVAL`] and
/// with no read in flight, queues the next read. Never waits for the runtime.
pub fn refresh_async(world: &mut World) {
    let source = current(world);
    let Some(dir) = source.dir else {
        return;
    };
    let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
    remote.poll();
    let due = remote
        .last_refresh
        .is_none_or(|at| at.elapsed() >= REFRESH_INTERVAL);
    if !due || remote.refreshing.is_some() {
        return;
    }
    let job = remote.read_job();
    match remote.try_queue(&dir, JobKind::Refresh, job) {
        Ok(ticket) => {
            remote.refreshing = Some(ticket);
            remote.last_refresh = Some(Instant::now());
        }
        // The queue is full: the next frame asks again.
        Err(QueueError::Full) => {}
        Err(QueueError::Closed(err)) => remote.error = Some(err.to_string()),
    }
}

fn rows_of(answer: &Value) -> Vec<RemoteRow> {
    answer
        .get("entities")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|row| {
                    Some(RemoteRow {
                        entity: row.get("entity")?.as_u64()?,
                        name: row.get("name").and_then(Value::as_str).map(str::to_owned),
                        kind: row.get("kind").and_then(Value::as_str).map(str::to_owned),
                        parent: row.get("parent").and_then(Value::as_u64),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Sets the remote selection (`add`: toggles `entity` in it instead) and reads the inspected
/// components again, waiting for the answer.
pub fn select_entities(world: &mut World, entities: &[u64], add: bool) {
    pick_entities(world, entities, add);
    refresh(world, true);
}

/// Sets the remote selection (`add`: toggles) and asks for a read on the next frame (the panel's
/// path: it does not wait).
pub(crate) fn pick_entities(world: &mut World, entities: &[u64], add: bool) {
    let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
    remote.last_refresh = None;
    if add {
        for entity in entities {
            if let Some(at) = remote.selection.iter().position(|e| e == entity) {
                remote.selection.remove(at);
            } else {
                remote.selection.push(*entity);
            }
        }
    } else {
        remote.selection = entities.iter().copied().take(MAX_SELECTED).collect();
    }
}

/// The rows of `rows` in tree order: `(index into rows, depth, has children)`, children right under
/// their parent in listing order. A row whose parent is not listed is a root. With `collapsed`, the
/// children of a collapsed row are left out.
#[must_use]
pub fn tree_order(rows: &[RemoteRow], collapsed: Option<&BTreeSet<u64>>) -> Vec<(usize, usize, bool)> {
    let index: HashMap<u64, usize> = rows.iter().enumerate().map(|(i, r)| (r.entity, i)).collect();
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut roots = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        match row.parent.and_then(|p| index.get(&p)).filter(|p| **p != i) {
            Some(parent) => children.entry(*parent).or_default().push(i),
            None => roots.push(i),
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut seen = vec![false; rows.len()];
    // Depth first without recursion (a deep hierarchy cannot overflow the stack); the whole tree is
    // walked, the children of a collapsed row are walked hidden.
    let mut stack: Vec<(usize, usize, bool)> = roots.iter().rev().map(|i| (*i, 0, false)).collect();
    while let Some((i, depth, hidden)) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        let kids = children.get(&i).map_or(&[][..], Vec::as_slice);
        if !hidden {
            out.push((i, depth, !kids.is_empty()));
        }
        let hide = hidden || collapsed.is_some_and(|c| c.contains(&rows[i].entity));
        stack.extend(kids.iter().rev().map(|k| (*k, depth + 1, hide)));
    }
    // A parent cycle (a listing taken mid-change) leaves rows unreached: show them at the root.
    for (i, done) in seen.iter().enumerate() {
        if !done {
            out.push((i, 0, children.contains_key(&i)));
        }
    }
    out
}

/// Splits a field path (`translation.x`, `color[2]`, `/translation/0`) into JSON keys and indices.
fn path_steps(path: &str) -> Vec<String> {
    path.split(['.', '/', '[', ']'])
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The value at `steps` inside `value`, mutable.
fn field_mut<'v>(value: &'v mut Value, steps: &[String]) -> Option<&'v mut Value> {
    let mut cursor = value;
    for step in steps {
        cursor = match cursor {
            Value::Object(map) => map.get_mut(step)?,
            Value::Array(items) => items.get_mut(step.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cursor)
}

/// Sets field `path` (empty: the whole component) of component `component` to `value` on every
/// selected remote entity that has the component, in one `scene.apply_edits` transaction, then
/// reads the entities back. Answers `{ applied, entities, values }`.
///
/// # Errors
///
/// [`codes::NO_SELECTION`] without a remote source or selection, [`codes::BAD_PATH`] when the path
/// names no field, and the transport's codes.
pub fn set_field(world: &mut World, component: &str, path: &str, value: Value) -> Result<Value, RpcError> {
    let source = current(world);
    let Some(dir) = source.dir else {
        return Err(error(
            codes::NO_SELECTION,
            "select a launched game or another runtime first (editor.remote_select)",
        ));
    };
    let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
    if remote.selection.is_empty() {
        return Err(error(codes::NO_SELECTION, "no remote entity is selected"));
    }
    let edits = remote.edits_for(component, path, &value)?;
    let entities: Vec<Value> = edits.iter().map(|e| e["entity"].clone()).collect();
    let count = edits.len();
    let job = remote.edit_job(edits);
    let out = remote
        .queue_and_wait(&dir, JobKind::Edit, job)
        .map_err(|e| e.rpc())?;
    remote.poll();
    let Ok(edit) = out.downcast::<EditOut>() else {
        return Err(error(codes::CALL_FAILED, "the edit answered the wrong type"));
    };
    let EditOut { result, read } = *edit;
    remote.last_refresh = Some(Instant::now());
    remote.take_read(read, false);
    result.map_err(|e| e.rpc())?;
    let values: Vec<Value> = remote
        .inspected
        .iter()
        .map(|(entity, components)| json!({ "entity": entity, "value": components.get(component) }))
        .collect();
    Ok(json!({ "applied": count, "entities": entities, "values": values }))
}

// ---------------------------------------------------------------------------
// Panels
// ---------------------------------------------------------------------------

/// Which panel draws the source switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// The Outliner.
    Outliner,
    /// The Inspector.
    Inspector,
}

/// What the panel should show under the switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// The edit world.
    Edit,
    /// The in-process play world.
    Play,
    /// A runtime; the switch already drew the panel's remote view.
    Remote,
}

/// Draws the source switch and the Live link toggle above the Outliner or the Inspector. With a
/// runtime selected it also draws the panel's remote view and answers [`Shown::Remote`]; otherwise
/// the caller draws its panel on the world [`Shown`] names.
pub fn source_switch(ui: &mut egui::Ui, world: &mut World, pane: Pane) -> Shown {
    let list = sources(world);
    let shown = current(world);
    if list.len() > 1
        || world
            .get_resource::<crate::live_link::LiveLink>()
            .is_some_and(|l| l.on)
    {
        ui.horizontal(|ui| {
            let mut chosen = shown.id.clone();
            egui::ComboBox::from_label(tr!("ed-remote-world-source", "Source"))
                .selected_text(shown.label.clone())
                .show_ui(ui, |ui| {
                    for source in &list {
                        ui.selectable_value(&mut chosen, source.id.clone(), source.label.clone());
                    }
                });
            if chosen != shown.id {
                let _ = select_source(world, &chosen);
            }
            crate::live_link::toggle_ui(ui, world);
        });
    }
    if !shown.is_remote() {
        return if shown.id == PLAY {
            Shown::Play
        } else {
            Shown::Edit
        };
    }
    let warn = crate::theme::tokens(world).warn;
    ui.colored_label(
        warn,
        tr!(
            "ed-remote-world-a-running-game-changes-are",
            "{ $label }: a running game. Changes are not saved to the level.",
            label = shown.label
        ),
    );
    ui.colored_label(warn, crate::remote_branch::lost_on_stop_notice());
    crate::remote_branch::pump(world);
    // One read per egui frame, however many passes and panels draw it.
    let frame = ui.ctx().cumulative_frame_nr();
    let fresh = world
        .get_resource::<RemoteWorld>()
        .is_some_and(|r| r.refreshed_frame == Some(frame));
    if !fresh {
        refresh_async(world);
        let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
        remote.refreshed_frame = Some(frame);
        // Keep the remote view live while it is shown; answers in flight come back sooner.
        let soon = if remote.busy() {
            Duration::from_millis(50)
        } else {
            REFRESH_INTERVAL
        };
        ui.ctx().request_repaint_after(soon);
    }
    if let Some(err) = world.get_resource::<RemoteWorld>().and_then(|r| r.error.clone()) {
        let color = crate::theme::tokens(world).error;
        ui.colored_label(color, err);
    }
    match pane {
        Pane::Outliner => remote_outliner(ui, world),
        Pane::Inspector => remote_inspector(ui, world),
    }
    Shown::Remote
}

impl RemoteWorld {
    /// Whether an Outliner action (`acting`) in egui frame `frame` is the frame's first; a repeated
    /// pass of the frame is ignored.
    fn first_outliner_action(&mut self, frame: u64, acting: bool) -> bool {
        if !acting {
            return true;
        }
        if self.outliner_frame == Some(frame) {
            return false;
        }
        self.outliner_frame = Some(frame);
        true
    }
}

/// The text of a tree row: indented by `depth`, a marker on a row with children (open or closed).
fn tree_label(row: &RemoteRow, depth: usize, has_children: bool, open: bool) -> String {
    let indent = "    ".repeat(depth);
    let marker = match (has_children, open) {
        (false, _) => "",
        (true, true) => "\u{25be} ",
        (true, false) => "\u{25b8} ",
    };
    format!("{indent}{marker}{}", row.label())
}

/// The remote Outliner: the runtime's entities as a tree of keyboard rows, a page at a time.
fn remote_outliner(ui: &mut egui::Ui, world: &mut World) {
    let mut remote = world.remove_resource::<RemoteWorld>().unwrap_or_default();
    let collapsed = remote.collapsed();
    let visible = tree_order(&remote.rows, Some(&collapsed));
    let labels: Vec<String> = visible
        .iter()
        .map(|(i, depth, kids)| {
            let row = &remote.rows[*i];
            tree_label(row, *depth, *kids, !collapsed.contains(&row.entity))
        })
        .collect();
    ui.label(tr!(
        "ed-remote-world-entities",
        "{ $len } entities",
        len = remote.rows.len()
    ));
    let selected = remote.selection.first().and_then(|first| {
        visible
            .iter()
            .position(|(i, _, _)| remote.rows[*i].entity == *first)
    });
    // Show or hide the selected row's children (the mouse path; Left / Right on a row from the
    // keyboard).
    let toggle_target = selected
        .filter(|at| visible[*at].2)
        .map(|at| remote.rows[visible[at].0].entity);
    let toggle = ui
        .add_enabled_ui(toggle_target.is_some(), |ui| {
            crate::agent_parity::action_button(ui, &crate::agent_parity::REMOTE_TOGGLE_CHILDREN)
        })
        .inner
        .clicked();
    // A row's context menu offers the branch actions (Save branch as prefab, Copy path).
    let row_entities: Vec<u64> = visible.iter().map(|(i, _, _)| remote.rows[*i].entity).collect();
    let mut branch_action = None;
    let keys = crate::canvas_keys::list_rows_menu(
        ui,
        "remote-outliner",
        &mut remote.keys,
        crate::canvas_keys::Rows {
            len: labels.len(),
            height: crate::canvas_keys::LIST_HEIGHT,
            selected,
            name: &|i| labels.get(i).cloned().unwrap_or_default(),
            menu: &mut |ui, i| {
                if let Some(entity) = row_entities.get(i).copied()
                    && let Some(action) = crate::remote_branch::menu_items(ui, entity)
                {
                    branch_action = Some(action);
                }
            },
        },
    );
    let add = ui.input(|i| i.modifiers.command);
    let mut pick = None;
    let mut fold: Option<(u64, bool)> = toggle_target
        .filter(|_| toggle)
        .map(|entity| (entity, !collapsed.contains(&entity)));
    let mut focus_parent = None;
    for key in keys {
        match key {
            crate::canvas_keys::RowKey::Activate(i) => {
                if let Some((row, _, _)) = visible.get(i) {
                    pick = Some(remote.rows[*row].entity);
                }
            }
            crate::canvas_keys::RowKey::Arrow {
                row: i,
                dx,
                alt: false,
                ..
            } if dx != 0 => {
                let Some((row, _, kids)) = visible.get(i).copied() else {
                    continue;
                };
                let entity = remote.rows[row].entity;
                let open = !collapsed.contains(&entity);
                match (dx, kids, open) {
                    (-1, true, true) => fold = Some((entity, true)),
                    (-1, _, _) => {
                        focus_parent = remote.rows[row]
                            .parent
                            .and_then(|p| visible.iter().position(|(r, _, _)| remote.rows[*r].entity == p));
                    }
                    (1, true, false) => fold = Some((entity, false)),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let full = remote.rows.len() >= remote.pages.max(1) * PAGE && remote.pages < MAX_PAGES;
    let more = full && crate::agent_parity::action_button(ui, &crate::agent_parity::REMOTE_MORE).clicked();
    let acting = more || pick.is_some() || fold.is_some();
    if !remote.first_outliner_action(ui.ctx().cumulative_frame_nr(), acting) {
        pick = None;
        fold = None;
    } else if more {
        remote.pages = remote.pages.max(1) + 1;
        remote.last_refresh = None;
    }
    if let Some((entity, collapse)) = fold {
        remote.set_collapsed(entity, collapse);
    }
    if let Some(at) = focus_parent {
        remote.keys.focus(at);
    }
    let selected_entity = remote.selection.first().copied();
    world.insert_resource(remote);
    if let Some(action) = crate::remote_branch::buttons(ui, world, selected_entity) {
        branch_action = Some(action);
    }
    if let Some(action) = branch_action {
        crate::remote_branch::run(ui, world, action);
    }
    if let Some(entity) = pick {
        pick_entities(world, &[entity], add);
    }
}

/// What the Inspector's fields did this pass.
#[derive(Default)]
struct FieldPass {
    /// The field changed: `(path, value)`.
    changed: Option<(String, Value)>,
    /// A field is mid-gesture: a number being dragged or a text field being typed in.
    active: bool,
}

/// The remote Inspector: the selected entities' components, field by field. An edit is shown at
/// once and sent as one transaction when its gesture ends.
fn remote_inspector(ui: &mut egui::Ui, world: &mut World) {
    let dir = current(world).dir;
    let Some(remote) = world.get_resource::<RemoteWorld>() else {
        return;
    };
    let Some((entity, components)) = remote.inspected.first().cloned() else {
        ui.label(tr!(
            "ed-remote-world-select-an-entity-in-the",
            "Select an entity in the Outliner."
        ));
        return;
    };
    let count = remote.inspected.len();
    let types = remote.types.clone();
    let schemas = remote.schemas.clone();
    let assets = world
        .get_resource::<crate::inspector::AssetCatalog>()
        .map(|catalog| std::sync::Arc::clone(&catalog.entries))
        .unwrap_or_default();
    let name = remote
        .rows
        .iter()
        .find(|r| r.entity == entity)
        .map_or_else(|| format!("Entity {entity}"), RemoteRow::label);
    ui.strong(name);
    if count > 1 {
        ui.label(tr!(
            "ed-remote-world-edits-apply-to-the-selected",
            "Edits apply to the { $count } selected entities that have the component.",
            count = count
        ));
    }
    let registry = world.get_resource::<AppTypeRegistry>().cloned();
    let registry = registry.as_ref().map(|r| r.read());
    let mut edit: Option<(String, String, Value)> = None;
    let mut active = false;
    egui::ScrollArea::vertical()
        .id_salt("remote-inspector")
        .show(ui, |ui| {
            for (component, value) in &components {
                egui::CollapsingHeader::new(component.as_str())
                    .id_salt(("remote-component", component))
                    .default_open(true)
                    .show(ui, |ui| {
                        let path = types.get(component);
                        let info = registry
                            .as_deref()
                            .and_then(|registry| Some(registry.get_with_type_path(path?)?.type_info()));
                        let schema = path.and_then(|path| schemas.get(path)).filter(|s| !s.is_null());
                        let ty = FieldType {
                            info,
                            schema,
                            asset_filter: None,
                        };
                        let mut value = value.clone();
                        let mut pass = FieldPass::default();
                        field_ui(ui, component, "", &mut value, ty, &assets, &mut pass);
                        active |= pass.active;
                        if let Some((path, value)) = pass.changed {
                            edit = Some((component.clone(), path, value));
                        }
                    });
            }
        });
    drop(registry);
    let dragging = ui.ctx().dragged_id().is_some() || ui.input(|i| i.pointer.any_down());
    let mut remote = world.resource_mut::<RemoteWorld>();
    if let Some((component, path, value)) = edit {
        // A different field's edit ends the one before it (sent first, in order).
        let other = remote
            .pending
            .as_ref()
            .is_some_and(|p| p.component != component || p.path != path);
        if other && let Some(dir) = dir.as_deref() {
            remote.send_pending(dir);
        }
        remote.pending = Some(PendingEdit {
            component,
            path,
            value,
        });
        remote.preview_pending();
    }
    // The gesture is over (the drag ended, the text field was left): one transaction.
    if !active
        && !dragging
        && remote.pending.is_some()
        && let Some(dir) = dir.as_deref()
    {
        remote.send_pending(dir);
    }
}

/// The type of field `step` inside a value of type `info` (a struct field by name or index, a
/// tuple field, a list or array item, a map value, an option's inner type).
fn field_info(info: &'static TypeInfo, step: &str) -> Option<&'static TypeInfo> {
    let index = step.parse::<usize>().ok();
    match info {
        TypeInfo::Struct(s) => match index {
            Some(i) => s.field_at(i),
            None => s.field(step),
        }?
        .type_info(),
        TypeInfo::TupleStruct(s) => s.field_at(index?)?.type_info(),
        TypeInfo::Tuple(t) => t.field_at(index?)?.type_info(),
        TypeInfo::List(l) => l.item_info(),
        TypeInfo::Array(a) => a.item_info(),
        TypeInfo::Map(m) => m.value_info(),
        _ => None,
    }
}

/// One variant an enum value can be switched to in the remote Inspector: its name and the value a
/// switch writes (the name for a unit variant, `{ name: payload }` for a data-carrying one).
#[derive(Debug, Clone, PartialEq)]
struct VariantChoice {
    name: String,
    value: Value,
}

impl VariantChoice {
    fn unit(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            value: Value::String(name.to_owned()),
        }
    }
}

/// The unit variants of `info` when it is an enum (`None` otherwise).
fn unit_variants(info: Option<&'static TypeInfo>) -> Option<Vec<VariantChoice>> {
    let TypeInfo::Enum(e) = info? else {
        return None;
    };
    let names: Vec<VariantChoice> = e
        .iter()
        .filter(|v| matches!(v, VariantInfo::Unit(_)))
        .map(|v| VariantChoice::unit(v.name()))
        .collect();
    (!names.is_empty()).then_some(names)
}

/// Every variant of the enum a runtime's JSON Schema describes (`oneOf`): a `const` entry is a
/// unit variant; an object entry with one property is a data-carrying variant, written as
/// `{ name: payload }` with the payload at [`schema_default`]. `None` when `schema` is not such an
/// enum.
fn schema_variants(schema: Option<&Value>) -> Option<Vec<VariantChoice>> {
    let _span = tracing::trace_span!(target: "regia_editor", "remote_enum_defaults").entered();
    schema_variants_at_depth(schema, SCHEMA_DEFAULT_DEPTH)
}

fn schema_variants_at_depth(schema: Option<&Value>, depth: usize) -> Option<Vec<VariantChoice>> {
    let choices: Vec<VariantChoice> = schema?
        .get("oneOf")?
        .as_array()?
        .iter()
        .filter_map(|variant| {
            if let Some(name) = variant.get("const").and_then(Value::as_str) {
                return Some(VariantChoice::unit(name));
            }
            let properties = variant.get("properties")?.as_object()?;
            if properties.len() != 1 {
                return None;
            }
            let (name, payload) = properties.iter().next()?;
            let mut tagged = Map::new();
            tagged.insert(name.clone(), schema_default(payload, depth));
            Some(VariantChoice {
                name: name.clone(),
                value: Value::Object(tagged),
            })
        })
        .collect();
    (!choices.is_empty()).then_some(choices)
}

/// How deep [`schema_default`] follows nested objects, arrays and variants (a runtime's schema
/// is depth-limited too; this bounds a self-similar one).
const SCHEMA_DEFAULT_DEPTH: usize = 8;

/// The value a field described by `schema` starts at when a variant switch creates it: its
/// `const`, `null` for a nullable, the first variant of an enum, every property of an object, the
/// fixed items of a tuple or a fixed-length array, an empty list or map, `0` (or the minimum when
/// above zero) for a number, `false`, and `""`.
fn schema_default(schema: &Value, depth: usize) -> Value {
    if let Some(value) = schema.get("const") {
        return value.clone();
    }
    if schema.get("nullable").and_then(Value::as_bool) == Some(true) || depth == 0 {
        return Value::Null;
    }
    if let Some(first) = schema_variants_at_depth(Some(schema), depth - 1).and_then(|v| v.into_iter().next())
    {
        return first.value;
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        return Value::Object(
            properties
                .iter()
                .map(|(key, field)| (key.clone(), schema_default(field, depth - 1)))
                .collect(),
        );
    }
    if let Some(prefix) = schema.get("prefixItems").and_then(Value::as_array) {
        return Value::Array(
            prefix
                .iter()
                .map(|item| schema_default(item, depth - 1))
                .collect(),
        );
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("array") => {
            let len = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            let item = schema
                .get("items")
                .map_or(Value::Null, |item| schema_default(item, depth - 1));
            Value::Array(std::iter::repeat_n(item, usize::try_from(len).unwrap_or(0)).collect())
        }
        Some("object") => json!({}),
        Some("number" | "integer") => {
            let minimum = schema.get("minimum").and_then(Value::as_f64).unwrap_or(0.0);
            if minimum > 0.0 {
                schema["minimum"].clone()
            } else if schema["type"] == "integer" {
                json!(0)
            } else {
                json!(0.0)
            }
        }
        Some("boolean") => Value::Bool(false),
        Some("string") => Value::String(String::new()),
        _ => Value::Null,
    }
}

/// The value variant `picked` of `choices` starts at.
fn variant_value(choices: &[VariantChoice], picked: &str) -> Option<Value> {
    choices.iter().find(|c| c.name == picked).map(|c| c.value.clone())
}

/// A choice of `choices` named `label`, showing `held`; answers the variant picked when it differs
/// from the one held (the held one keeps its payload as edited).
fn variant_combo(
    ui: &mut egui::Ui,
    id: egui::Id,
    label: &str,
    held: &str,
    choices: &[VariantChoice],
) -> Option<String> {
    let mut chosen = held.to_owned();
    let response = egui::ComboBox::new(id, label)
        .selected_text(held)
        .show_ui(ui, |ui| {
            for choice in choices {
                ui.selectable_value(&mut chosen, choice.name.clone(), choice.name.as_str());
            }
        })
        .response;
    if choices.iter().any(|c| c.value.is_object()) {
        response.on_hover_text(tr!(
            "ed-remote-world-variant-hover",
            "Choosing another variant starts its fields at their defaults"
        ));
    }
    (chosen != held).then_some(chosen)
}

/// The schema of the child `key` of a value described by `schema`: a struct property, the payload
/// of a data-carrying enum variant, a list item (a number), a map value or a tuple field.
fn schema_child<'a>(schema: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    let schema = schema?;
    if let Some(found) = schema.get("properties").and_then(|p| p.get(key)) {
        return Some(found);
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        // `{ "Variant": payload }`: the variant is the key, its payload the child.
        for variant in variants {
            if let Some(found) = variant.get("properties").and_then(|p| p.get(key)) {
                return Some(found);
            }
        }
    }
    let index = key.parse::<usize>().ok();
    if let (Some(index), Some(prefix)) = (index, schema.get("prefixItems").and_then(Value::as_array)) {
        return prefix.get(index);
    }
    if index.is_some()
        && let Some(items) = schema.get("items").filter(|items| items.is_object())
    {
        return Some(items);
    }
    schema
        .get("additionalProperties")
        .filter(|extra| extra.is_object())
}

/// The asset filter (`@AssetFilter`) of struct field `key` of `info`, when the editor knows the type.
fn info_asset_filter(info: Option<&'static TypeInfo>, key: &str) -> Option<&'static str> {
    let TypeInfo::Struct(s) = info? else {
        return None;
    };
    regia_ecs::attrs::EditorAttrs::from_custom(s.field(key)?.custom_attributes()).asset_filter
}

/// What the editor knows about the value being drawn: its registered type (when the editor loaded
/// it), the runtime's JSON Schema for it (when it described the type) and the asset filter its
/// field carries.
#[derive(Clone, Copy, Default)]
struct FieldType<'a> {
    info: Option<&'static TypeInfo>,
    schema: Option<&'a Value>,
    asset_filter: Option<&'a str>,
}

impl<'a> FieldType<'a> {
    /// The type of the child `key`: a struct field by name, a list item by index, an enum
    /// variant's payload.
    fn child(&self, key: &str) -> FieldType<'a> {
        // A data-carrying enum variant (`{ "Variant": ... }`): a one-field tuple variant's field.
        let info = match self.info {
            Some(TypeInfo::Enum(e)) => match e.variant(key) {
                Some(VariantInfo::Tuple(t)) if t.field_len() == 1 => {
                    t.field_at(0).and_then(|f| f.type_info())
                }
                _ => None,
            },
            Some(info) => field_info(info, key),
            None => None,
        };
        let schema = schema_child(self.schema, key);
        // A list's items keep the list field's filter (a `Vec<String>` of sounds).
        let inherited = key.parse::<usize>().ok().and(self.asset_filter);
        let from_type: Option<&'a str> = info_asset_filter(self.info, key);
        let asset_filter = from_type
            .or_else(|| {
                schema
                    .and_then(|s| s.get("x-asset-filter"))
                    .and_then(Value::as_str)
            })
            .or(inherited);
        FieldType {
            info,
            schema,
            asset_filter,
        }
    }

    /// The variants when the value is an enum: every variant the runtime's schema names (it says
    /// how to build a data-carrying one), else the unit variants of the editor's own type.
    fn variants(&self) -> Option<Vec<VariantChoice>> {
        schema_variants(self.schema).or_else(|| unit_variants(self.info))
    }
}

/// The most paths an asset picker lists.
const ASSET_PICKER_ROWS: usize = 500;

/// A picker next to a text field whose type carries an asset filter: a search over the project's
/// matching assets. Answers the path picked.
fn asset_picker(
    ui: &mut egui::Ui,
    id: egui::Id,
    label: &str,
    filter: &str,
    current: &str,
    assets: &[(String, crate::dnd::ContentKind)],
) -> Option<String> {
    let search_id = id.with("asset-search");
    let mut picked = None;
    ui.menu_button("\u{1f50d}", |ui| {
        let mut search = ui.data(|d| d.get_temp::<String>(search_id)).unwrap_or_default();
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut search)
                .hint_text(tr!("ed-remote-world-search", "search")),
        );
        crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-remote-world-search-2", "Search { $label }", label = label),
        );
        ui.data_mut(|d| d.insert_temp(search_id, search.clone()));
        let choices = crate::inspector::impls::asset_choices(filter, &search, assets);
        if choices.is_empty() {
            ui.weak(tr!(
                "ed-remote-world-no-assets",
                "no { $filter } assets",
                filter = filter
            ));
        }
        for path in choices.into_iter().take(ASSET_PICKER_ROWS) {
            if ui.selectable_label(path == current, path).clicked() {
                picked = Some(path.to_owned());
                ui.close();
            }
        }
    })
    .response
    .on_hover_text(tr!(
        "ed-remote-world-pick-a-asset",
        "Pick a { $filter } asset",
        filter = filter
    ));
    picked
}

/// Draws `value`'s leaves as editable fields (`ty`: what the editor knows of its type) and
/// records in `pass` the field the user changed and whether a gesture is under way.
fn field_ui(
    ui: &mut egui::Ui,
    component: &str,
    path: &str,
    value: &mut Value,
    ty: FieldType<'_>,
    assets: &[(String, crate::dnd::ContentKind)],
    pass: &mut FieldPass,
) {
    let label = path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(component)
        .to_owned();
    let id = ui.id().with(("remote-field", component, path));
    match value {
        Value::Number(number) => {
            let mut v = number.as_f64().unwrap_or(0.0);
            let integer = number.is_i64() || number.is_u64();
            ui.horizontal(|ui| {
                ui.label(&label);
                // Typed text is taken on Enter or when the field is left, not per keystroke.
                let mut drag = egui::DragValue::new(&mut v)
                    .speed(if integer { 1.0 } else { 0.01 })
                    .update_while_editing(false);
                if integer {
                    drag = drag.max_decimals(0);
                }
                let response = ui.add(drag).on_hover_text(format!("{component}{path}"));
                let response = crate::a11y_audit::named_drag_value(response, &label, v);
                if response.dragged() {
                    pass.active = true;
                }
                if response.changed() {
                    let next = if integer {
                        json!(v.round() as i64)
                    } else {
                        serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)
                    };
                    if !next.is_null() {
                        *value = next.clone();
                        pass.changed = Some((path.to_owned(), next));
                    }
                }
            });
        }
        Value::Bool(flag) => {
            if ui.checkbox(flag, &label).changed() {
                pass.changed = Some((path.to_owned(), Value::Bool(*flag)));
            }
        }
        Value::String(text) => match ty.variants() {
            // An enum (the runtime's schema or the editor's type): a choice of its variants.
            Some(variants) => {
                if let Some(picked) = variant_combo(ui, id, &label, text, &variants)
                    && let Some(next) = variant_value(&variants, &picked)
                {
                    *value = next.clone();
                    pass.changed = Some((path.to_owned(), next));
                }
            }
            // Text (an asset path is a project-relative path): sent when the field is left.
            None => {
                ui.horizontal(|ui| {
                    ui.label(&label);
                    let response = ui.add(crate::controls::floor_singleline(ui, text).id(id));
                    let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, &label);
                    if response.has_focus() {
                        pass.active = true;
                    }
                    if response.changed() {
                        pass.changed = Some((path.to_owned(), Value::String(text.clone())));
                    }
                    // An asset field: a picker over the project's matching assets (KI-ED-007).
                    if let Some(filter) = ty.asset_filter
                        && let Some(picked) = asset_picker(ui, id, &label, filter, text, assets)
                        && picked != *text
                    {
                        text.clone_from(&picked);
                        pass.changed = Some((path.to_owned(), Value::String(picked)));
                    }
                });
            }
        },
        Value::Array(items) => {
            ui.label(&label);
            ui.indent(("remote-array", component, path), |ui| {
                for (index, item) in items.iter_mut().enumerate() {
                    let item_ty = ty.child(&index.to_string());
                    field_ui(
                        ui,
                        component,
                        &format!("{path}/{index}"),
                        item,
                        item_ty,
                        assets,
                        pass,
                    );
                }
            });
        }
        Value::Object(map) => {
            // A data-carrying enum variant (`{ "Variant": ... }`): a choice of the variant, then
            // its fields.
            let variants = ty.variants();
            let held = variants.as_deref().and_then(|choices| {
                let key = map.keys().next().filter(|_| map.len() == 1)?;
                choices.iter().any(|c| &c.name == key).then(|| key.clone())
            });
            if let (Some(choices), Some(held)) = (variants.as_deref(), held.as_deref()) {
                if let Some(picked) = variant_combo(ui, id, &label, held, choices)
                    && let Some(next) = variant_value(choices, &picked)
                {
                    *value = next.clone();
                    pass.changed = Some((path.to_owned(), next));
                    return;
                }
            } else if !path.is_empty() {
                ui.label(&label);
            }
            ui.indent(("remote-object", component, path), |ui| {
                for (key, item) in map.iter_mut() {
                    let item_ty = ty.child(key);
                    field_ui(
                        ui,
                        component,
                        &format!("{path}/{key}"),
                        item,
                        item_ty,
                        assets,
                        pass,
                    );
                }
            });
        }
        Value::Null => {
            ui.label(tr!("ed-remote-world-none", "{ $label }: none", label = label));
        }
    }
}

// ---------------------------------------------------------------------------
// Agent methods
// ---------------------------------------------------------------------------

fn status_json(world: &World) -> Value {
    let source = current(world);
    let remote = world.get_resource::<RemoteWorld>();
    let pages = remote.map_or(1, |r| r.pages.max(1));
    // Every listed row in tree order (collapsed rows' children included), with its depth.
    let entities: Vec<Value> = remote.map_or_else(Vec::new, |r| {
        tree_order(&r.rows, None)
            .into_iter()
            .map(|(i, depth, _)| {
                let row = &r.rows[i];
                json!({
                    "entity": row.entity, "name": row.name, "kind": row.kind,
                    "parent": row.parent, "depth": depth,
                })
            })
            .collect()
    });
    json!({
        "source": source.to_json(),
        "connected": remote.is_some_and(RemoteWorld::connected),
        "error": remote.and_then(|r| r.error.clone()),
        "entities": entities,
        "collapsed": remote.map_or_else(Vec::new, |r| r.collapsed().into_iter().collect()),
        "pages": pages,
        "selection": remote.map_or_else(Vec::new, |r| r.selection.clone()),
        "inspected": remote.map_or_else(Vec::new, |r| r.inspected.iter().map(|(entity, components)| json!({
            "entity": entity, "components": components,
        })).collect()),
    })
}

/// `editor.remote_sources`.
fn editor_remote_sources(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let list: Vec<Value> = sources(world).iter().map(RemoteSource::to_json).collect();
    Ok(json!({ "current": current(world).id, "sources": list }))
}

/// The entity ids of array param `name` (absent or null: none).
fn id_list(params: &Value, name: &str) -> Result<Vec<u64>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_u64()
                    .ok_or_else(|| RpcError::wrong_type(name, "an array of entity ids"))
            })
            .collect(),
        Some(_) => Err(RpcError::wrong_type(name, "an array of entity ids")),
    }
}

/// `editor.remote_select { source?, entities?, add?, pages?, collapse?, expand? }`.
fn editor_remote_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    match params.get("source") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) => select_source(world, id)?,
        Some(_) => return Err(RpcError::wrong_type("source", "a source id string")),
    }
    let (collapse, expand) = (id_list(params, "collapse")?, id_list(params, "expand")?);
    if !collapse.is_empty() || !expand.is_empty() {
        let mut remote = world.get_resource_or_insert_with(RemoteWorld::default);
        for entity in collapse {
            remote.set_collapsed(entity, true);
        }
        for entity in expand {
            remote.set_collapsed(entity, false);
        }
    }
    match params.get("pages") {
        None | Some(Value::Null) => {}
        Some(v) => {
            let pages = v
                .as_u64()
                .filter(|n| *n >= 1)
                .ok_or_else(|| RpcError::wrong_type("pages", "a whole number from 1"))?;
            world.get_resource_or_insert_with(RemoteWorld::default).pages =
                usize::try_from(pages).unwrap_or(MAX_PAGES).min(MAX_PAGES);
        }
    }
    let add = params.get("add").and_then(Value::as_bool).unwrap_or(false);
    match params.get("entities") {
        None | Some(Value::Null) => refresh(world, true),
        Some(Value::Array(items)) => {
            let entities: Vec<u64> = items
                .iter()
                .map(|v| {
                    v.as_u64()
                        .ok_or_else(|| RpcError::wrong_type("entities", "an array of entity ids"))
                })
                .collect::<Result<_, _>>()?;
            if !current(world).is_remote() {
                return Err(error(
                    codes::NO_SELECTION,
                    "`entities` selects in a runtime: select a launched game or another runtime first",
                ));
            }
            select_entities(world, &entities, add);
        }
        Some(_) => return Err(RpcError::wrong_type("entities", "an array of entity ids")),
    }
    let status = status_json(world);
    if current(world).is_remote()
        && let Some(err) = world.get_resource::<RemoteWorld>().and_then(|r| r.error.clone())
        && !world
            .get_resource::<RemoteWorld>()
            .is_some_and(RemoteWorld::connected)
    {
        return Err(error(codes::NOT_CONNECTED, err));
    }
    Ok(status)
}

/// `editor.remote_set { component, path?, value }`.
fn editor_remote_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::launch_grant::refuse_assistant_edit(world)?;
    let component = params
        .get("component")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            RpcError::invalid_params("`component` (the short name scene.get_entity shows) is required")
        })?
        .to_owned();
    let path = match params.get("path") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(p)) => p.clone(),
        Some(_) => return Err(RpcError::wrong_type("path", "a field path string")),
    };
    let value = params
        .get("value")
        .cloned()
        .ok_or_else(|| RpcError::invalid_params("`value` is required"))?;
    set_field(world, &component, &path, value)
}

const STATUS_RESULT: &str = "{ source: { id, label, kind, remote, agent_dir }, connected, error, \
    entities: [{ entity, name, kind, parent, depth }], collapsed, pages, selection, \
    inspected: [{ entity, components }] }";

/// The remote view's methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.remote_sources",
                tool: "remote_sources",
                description: "The sources the Outliner and Inspector can show: `edit`, `play` while play runs, \
                    `launch` for a running editor.launch, `device` for a running Android launch's game (its dev transport, \
                    ADR-8472), `pie-server` / `pie-client-<k>` for separate-process PIE \
                    children and `attached-<n>` runtimes. `current` is the one shown now.",
                params: &[],
                result: "{ current, sources: [{ id, label, kind, remote, agent_dir }] }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_remote_sources as Handler,
        ),
        (
            MethodSchema {
                name: "editor.remote_select",
                tool: "remote_select",
                description: "Pick the Outliner and Inspector source (a runtime is read through its own agent \
                    server: scene.query_entities, scene.get_entity) and, for a runtime, select its entities. \
                    Answers the remote tree (every row in tree order with its parent and depth; `collapsed` \
                    rows hide their children in the panel, kept per source), the selection and the selected \
                    entities' components. remote_no_source, remote_not_connected, remote_no_selection.",
                params: &[
                    ParamSchema {
                        name: "source",
                        kind: "string",
                        required: false,
                        description: "A source id from editor.remote_sources (default: keep the current one).",
                    },
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: false,
                        description: "Runtime entity ids to select (a runtime source only).",
                    },
                    ParamSchema {
                        name: "add",
                        kind: "boolean",
                        required: false,
                        description: "With `entities`: toggle them in the selection instead of replacing it.",
                    },
                    ParamSchema {
                        name: "pages",
                        kind: "integer",
                        required: false,
                        description: "Pages of 200 rows to read (default 1, at most 50).",
                    },
                    ParamSchema {
                        name: "collapse",
                        kind: "array",
                        required: false,
                        description: "Entity ids whose children the remote Outliner hides (Show or hide children).",
                    },
                    ParamSchema {
                        name: "expand",
                        kind: "array",
                        required: false,
                        description: "Entity ids whose children the remote Outliner shows again.",
                    },
                ],
                result: STATUS_RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            editor_remote_select as Handler,
        ),
        (
            MethodSchema {
                name: "editor.remote_set",
                tool: "remote_set",
                description: "The remote Inspector's edit: set a field (or the whole component) on every selected \
                    runtime entity that has the component, in one scene.apply_edits transaction, then read them \
                    back. Changes are not saved to the level. An assistant needs the drive seat: \
                    seat_staging_unsupported. remote_no_selection, remote_bad_path, remote_not_connected, \
                    remote_call_failed.",
                params: &[
                    ParamSchema {
                        name: "component",
                        kind: "string",
                        required: true,
                        description: "The component's short name, as editor.remote_select shows it (\"Transform\").",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "The field inside the component's value (`translation/0`, `color.r`); default \
                            the whole value.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "any",
                        required: true,
                        description: "The new value, in the form editor.remote_select shows.",
                    },
                ],
                result: "{ applied, entities, values: [{ entity, value }] }",
                mutating: true,
                permission: Permission::Play,
            },
            editor_remote_set as Handler,
        ),
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// More and a row pick act once per egui frame.
    #[test]
    fn an_outliner_click_acts_once_per_frame() {
        let mut remote = RemoteWorld::default();
        assert!(remote.first_outliner_action(5, true), "the frame's first click");
        assert!(
            !remote.first_outliner_action(5, true),
            "a repeated pass of frame 5"
        );
        assert!(
            remote.first_outliner_action(5, false),
            "no action: nothing to drop"
        );
        assert!(remote.first_outliner_action(6, true));
    }

    /// A transport over a fixed world: answers the three scene calls the remote view makes.
    pub(crate) struct FakeRuntime {
        pub(crate) entities: Vec<(u64, String, Value)>,
        pub(crate) calls: Vec<String>,
        /// `(child, parent)` pairs the listing reports.
        pub(crate) parents: Vec<(u64, u64)>,
        /// A component of a game type the editor never loaded, on entity 5: its value and the
        /// `types.describe` schema the runtime answers for it (KI-ED-007).
        pub(crate) gear: Option<(Value, Value)>,
    }

    impl RemoteTransport for std::sync::Arc<Mutex<FakeRuntime>> {
        fn call(&mut self, method: &str, params: Value) -> Result<Value, RemoteError> {
            let mut rt = self
                .lock()
                .map_err(|_| RemoteError::Connection("poisoned".into()))?;
            rt.calls.push(method.to_owned());
            match method {
                "scene.query_entities" => Ok(json!({ "entities": rt.entities.iter().map(|(e, n, _)| json!({
                    "entity": e, "name": n, "kind": null,
                    "parent": rt.parents.iter().find(|(c, _)| c == e).map(|(_, p)| *p) })).collect::<Vec<_>>() })),
                "scene.get_entity" => {
                    let id = params["entity"].as_u64().unwrap_or(0);
                    let (_, _, t) = rt
                        .entities
                        .iter()
                        .find(|(e, _, _)| *e == id)
                        .ok_or_else(|| RemoteError::Refused("no such entity".into()))?;
                    let mut components = json!({ "Transform": { "value": t } });
                    if let (5, Some((value, _))) = (id, &rt.gear) {
                        components["Gear"] = json!({ "type": "game::Gear", "value": value });
                    }
                    Ok(json!({ "components": components }))
                }
                "types.describe" => match &rt.gear {
                    Some((_, schema)) if params["type"] == json!("game::Gear") => {
                        Ok(json!({ "type": "game::Gear", "schema": schema }))
                    }
                    _ => Err(RemoteError::Refused("no such type".into())),
                },
                "scene.apply_edits" => {
                    for edit in params["edits"].as_array().cloned().unwrap_or_default() {
                        let id = edit["entity"].as_u64().unwrap_or(0);
                        if edit["component"] == "game::Gear" {
                            if let Some((gear, _)) = rt.gear.as_mut() {
                                *gear = edit["value"].clone();
                            }
                        } else if let Some(row) = rt.entities.iter_mut().find(|(e, _, _)| *e == id) {
                            row.2 = edit["value"].clone();
                        }
                    }
                    Ok(json!({ "applied": true }))
                }
                other => Err(RemoteError::Refused(format!("unknown {other}"))),
            }
        }
    }

    fn world_with_fake() -> (World, std::sync::Arc<Mutex<FakeRuntime>>, String) {
        let mut world = World::new();
        let dir = std::env::temp_dir().join("regia-remote-world-fake-never-read");
        let id = attach(&mut world, "Fake game", dir);
        select_source(&mut world, &id).expect("listed");
        let runtime = std::sync::Arc::new(Mutex::new(FakeRuntime {
            entities: vec![
                (5, "Crate".into(), json!({ "translation": [0.0, 1.0, 0.0] })),
                (9, "Lamp".into(), json!({ "translation": [2.0, 0.0, 0.0] })),
            ],
            calls: Vec::new(),
            parents: Vec::new(),
            gear: None,
        }));
        world
            .resource_mut::<RemoteWorld>()
            .set_transport(&id, Box::new(runtime.clone()));
        (world, runtime, id)
    }

    /// The schema a runtime answers for `game::Gear { mode: Mode, clip: String @AssetFilter("*.ogg") }`
    /// where `Mode` is `Idle | Run | Burst { power }` (what `types.describe` writes).
    fn gear_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": { "oneOf": [
                    { "const": "Idle" },
                    { "const": "Run" },
                    { "type": "object", "properties": { "Burst": { "type": "object",
                        "properties": { "power": { "type": "number" } } } }, "required": ["Burst"] },
                ] },
                "clip": { "type": "string", "x-asset-filter": "*.ogg" },
                "clips": { "type": "array", "items": { "type": "string", "x-asset-filter": "*.ogg" } },
            },
        })
    }

    #[test]
    fn a_runtime_schema_gives_enum_choices_and_asset_filters() {
        let schema = gear_schema();
        let root = FieldType {
            schema: Some(&schema),
            ..FieldType::default()
        };
        assert_eq!(
            root.child("mode").variants(),
            Some(vec![
                VariantChoice::unit("Idle"),
                VariantChoice::unit("Run"),
                VariantChoice {
                    name: "Burst".to_owned(),
                    value: json!({ "Burst": { "power": 0.0 } }),
                },
            ]),
            "every variant; the data-carrying Burst starts with its fields at their defaults"
        );
        assert_eq!(root.child("clip").asset_filter, Some("*.ogg"));
        assert_eq!(
            root.child("clips").child("2").asset_filter,
            Some("*.ogg"),
            "items keep it"
        );
        assert!(root.child("clip").variants().is_none(), "text is not an enum");
        assert_eq!(
            root.child("mode")
                .child("Burst")
                .child("power")
                .schema
                .map(|s| s["type"].clone()),
            Some(json!("number")),
            "a data-carrying variant's payload is reachable"
        );
        assert!(root.child("nope").schema.is_none());
    }

    /// KI-ED-007: a component of a type the editor never loaded still shows its enum as a choice,
    /// from the schema the runtime's `types.describe` answered (the editor's world has no registry).
    #[test]
    fn an_enum_of_a_type_the_editor_never_loaded_is_a_choice() {
        use crate::canvas_keys::test_input::frame;
        let (mut world, rt, _id) = world_with_fake();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        rt.lock().expect("lock").gear = Some((
            json!({ "mode": "Idle", "clip": "audio/hum.ogg", "clips": [] }),
            gear_schema(),
        ));
        select_entities(&mut world, &[5], false);
        // The read that showed Gear also described its type, once.
        refresh(&mut world, true);
        assert!(
            world.resource::<RemoteWorld>().schemas.contains_key("game::Gear"),
            "described: {:?}",
            world.resource::<RemoteWorld>().error
        );
        let described = |rt: &std::sync::Arc<Mutex<FakeRuntime>>| {
            rt.lock()
                .expect("lock")
                .calls
                .iter()
                .filter(|c| *c == "types.describe")
                .count()
        };
        assert_eq!(described(&rt), 1);
        refresh(&mut world, true);
        assert_eq!(described(&rt), 1, "a described type is not asked again");

        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let size = [600.0, 900.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Inspector), Shown::Remote);
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        let showing = |role: egui::accesskit::Role, value: &str| {
            update
                .nodes
                .iter()
                .any(|(_, n)| n.role() == role && n.value() == Some(value))
        };
        assert!(
            showing(egui::accesskit::Role::ComboBox, "Idle"),
            "`mode` is a choice showing Idle; nodes: {:?}",
            update
                .nodes
                .iter()
                .map(|(_, n)| (n.role(), n.value().map(str::to_owned)))
                .collect::<Vec<_>>()
        );
        assert!(
            !showing(egui::accesskit::Role::TextInput, "Idle"),
            "`mode` is not a text field"
        );
        // The `clip` field carries `@AssetFilter("*.ogg")`: its text field has a picker button.
        let pickers = update
            .nodes
            .iter()
            .filter(|(_, n)| n.label() == Some("\u{1f50d}"))
            .count();
        assert!(
            pickers >= 1,
            "an asset picker beside `clip`; nodes: {:?}",
            update
                .nodes
                .iter()
                .map(|(_, n)| (n.role(), n.label().map(str::to_owned)))
                .collect::<Vec<_>>()
        );
    }

    /// KI-ED-007: a data-carrying variant's starting value follows the runtime's schema, field
    /// by field (numbers with a positive minimum start there, a nullable is `null`, a fixed tuple
    /// and a fixed-length array keep their length).
    #[test]
    fn a_data_carrying_variant_starts_at_its_schema_defaults() {
        let schema = json!({ "oneOf": [
            { "type": "object", "required": ["Aim"], "properties": { "Aim": { "type": "object", "properties": {
                "at": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3 },
                "speed": { "type": "number", "minimum": 0.5 },
                "shots": { "type": "integer" },
                "armed": { "type": "boolean" },
                "tag": { "type": "string" },
                "target": { "type": "integer", "nullable": true },
                "pair": { "type": "array", "prefixItems": [{ "type": "number" }, { "type": "string" }] },
                "tags": { "type": "array", "items": { "type": "string" } },
                "kind": { "oneOf": [{ "const": "Soft" }, { "const": "Hard" }] },
            } } } },
            { "type": "object", "required": ["Wait"], "properties": { "Wait": { "type": "number" } } },
            { "const": "Off" },
        ] });
        let choices = schema_variants(Some(&schema)).expect("an enum");
        assert_eq!(
            choices.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["Aim", "Wait", "Off"]
        );
        assert_eq!(
            choices[0].value,
            json!({ "Aim": {
                "at": [0.0, 0.0, 0.0], "speed": 0.5, "shots": 0, "armed": false, "tag": "",
                "target": null, "pair": [0.0, ""], "tags": [], "kind": "Soft",
            } })
        );
        assert_eq!(choices[1].value, json!({ "Wait": 0.0 }));
        assert_eq!(choices[2].value, json!("Off"));
        assert_eq!(variant_value(&choices, "Wait"), Some(json!({ "Wait": 0.0 })));
        assert_eq!(variant_value(&choices, "Gone"), None);
        assert!(schema_variants(Some(&json!({ "type": "string" }))).is_none());
    }

    #[test]
    fn a_data_carrying_variant_default_keeps_the_depth_limit_through_nested_enums() {
        let mut schema = json!({ "type": "integer" });
        for _ in 0..12 {
            schema = json!({ "oneOf": [{ "properties": { "Nested": schema } }] });
        }
        let value = schema_default(&schema, 2);
        assert_eq!(value, json!({ "Nested": { "Nested": null } }));
    }

    /// KI-ED-007: the remote Inspector switches an enum field between unit and data-carrying
    /// variants: a data-carrying value shows its variant as a choice above its fields, and picking
    /// another variant (here through AccessKit clicks, as a screen reader or a pointer does) sends
    /// one edit of the whole field with the new variant's starting value.
    #[test]
    fn a_data_carrying_variant_is_chosen_in_the_remote_inspector() {
        use crate::canvas_keys::test_input::frame;
        use egui::accesskit::{Action, ActionRequest, Role, TreeId};
        let (mut world, rt, _id) = world_with_fake();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        rt.lock().expect("lock").gear = Some((
            json!({ "mode": { "Burst": { "power": 2.0 } }, "clip": "", "clips": [] }),
            gear_schema(),
        ));
        select_entities(&mut world, &[5], false);
        refresh(&mut world, true);

        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let size = [600.0, 900.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                source_switch(ui, &mut world, Pane::Inspector);
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        let node = |update: &egui::accesskit::TreeUpdate, role: Role, text: &str| {
            update
                .nodes
                .iter()
                .find(|(_, n)| n.role() == role && (n.value() == Some(text) || n.label() == Some(text)))
                .map(|(id, _)| *id)
        };
        let combo = node(&update, Role::ComboBox, "Burst").unwrap_or_else(|| {
            panic!(
                "`mode` holds Burst: a choice showing it; nodes: {:?}",
                update
                    .nodes
                    .iter()
                    .map(|(_, n)| (
                        n.role(),
                        n.label().map(str::to_owned),
                        n.value().map(str::to_owned)
                    ))
                    .collect::<Vec<_>>()
            )
        });
        assert!(
            update.nodes.iter().any(|(_, n)| n.label() == Some("power")),
            "Burst's fields stay under the choice"
        );
        let click = |target| {
            egui::Event::AccessKitActionRequest(ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: target,
                data: None,
            })
        };
        frame(&ctx, size, vec![click(combo)], &mut draw);
        let open = frame(&ctx, size, vec![], &mut draw);
        let run = node(&open, Role::Button, "Run")
            .or_else(|| {
                open.nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some("Run"))
                    .map(|(id, _)| *id)
            })
            .unwrap_or_else(|| {
                panic!(
                    "the open choice lists Run; nodes: {:?}",
                    open.nodes
                        .iter()
                        .map(|(_, n)| (n.role(), n.label().map(str::to_owned)))
                        .collect::<Vec<_>>()
                )
            });
        frame(&ctx, size, vec![click(run)], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        refresh(&mut world, true);
        let rt = rt.lock().expect("lock");
        let edits = rt.calls.iter().filter(|c| *c == "scene.apply_edits").count();
        assert_eq!(edits, 1, "one transaction for the pick: {:?}", rt.calls);
        assert_eq!(
            rt.gear.as_ref().map(|(value, _)| value["mode"].clone()),
            Some(json!("Run")),
            "the whole `mode` field became the unit variant Run"
        );
    }

    #[test]
    fn path_steps_accept_dots_slashes_and_indices() {
        assert_eq!(path_steps("translation.x"), vec!["translation", "x"]);
        assert_eq!(path_steps("/translation/0"), vec!["translation", "0"]);
        assert_eq!(path_steps("color[2]"), vec!["color", "2"]);
        let mut v = json!({ "translation": [1.0, 2.0, 3.0] });
        *field_mut(&mut v, &path_steps("translation/1")).expect("field") = json!(9.0);
        assert_eq!(v, json!({ "translation": [1.0, 9.0, 3.0] }));
        assert!(field_mut(&mut v, &path_steps("rotation")).is_none());
    }

    #[test]
    fn sources_list_edit_and_attached_runtimes() {
        let (world, _rt, id) = world_with_fake();
        let list = sources(&world);
        assert_eq!(list[0].id, EDIT);
        assert!(list.iter().any(|s| s.id == id && s.is_remote()));
        assert_eq!(current(&world).id, id);
    }

    #[test]
    fn selecting_an_unknown_source_is_refused() {
        let mut world = World::new();
        let err = select_source(&mut world, "launch").expect_err("no launch running");
        assert!(err.message.contains("no source"), "{err:?}");
    }

    #[test]
    fn remote_tree_and_multi_select_edit_apply_to_all() {
        let (mut world, rt, _id) = world_with_fake();
        refresh(&mut world, true);
        let remote = world.resource::<RemoteWorld>();
        assert_eq!(remote.rows.len(), 2, "{:?}", remote.error);
        assert_eq!(remote.rows[0].label(), "Crate");
        select_entities(&mut world, &[5, 9], false);
        assert_eq!(world.resource::<RemoteWorld>().inspected.len(), 2);
        let answer = set_field(&mut world, "Transform", "translation/1", json!(4.0)).expect("set");
        assert_eq!(answer["applied"], json!(2));
        let rt = rt.lock().expect("lock");
        assert_eq!(rt.entities[0].2, json!({ "translation": [0.0, 4.0, 0.0] }));
        assert_eq!(rt.entities[1].2, json!({ "translation": [2.0, 4.0, 0.0] }));
        assert!(
            rt.calls.iter().filter(|c| *c == "scene.apply_edits").count() == 1,
            "one transaction"
        );
    }

    #[test]
    fn a_bad_path_is_refused_before_any_call() {
        let (mut world, rt, _id) = world_with_fake();
        select_entities(&mut world, &[5], false);
        let err = set_field(&mut world, "Transform", "rotation/9", json!(1.0)).expect_err("bad path");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some(codes::BAD_PATH)
        );
        assert!(
            !rt.lock()
                .expect("lock")
                .calls
                .iter()
                .any(|c| c == "scene.apply_edits")
        );
    }

    /// A headless runtime: a scene world served by a real loopback agent server on its own thread,
    /// advertised in a unique agent directory (what a launched game with the agent feature does).
    pub(crate) struct HeadlessRuntime {
        pub(crate) dir: PathBuf,
        project: PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<RuntimeEnd>>,
    }

    /// What a stopped headless runtime reports: the Crate's translation and name.
    pub(crate) type RuntimeEnd = (Option<[f32; 3]>, Option<String>);

    /// The guid the runtime's "Crate" carries.
    pub(crate) const CRATE_GUID: u128 = 0x7833_0000_0000_4000_8000_0000_0000_0c0a;

    impl HeadlessRuntime {
        pub(crate) fn start(tag: &str) -> Self {
            Self::start_with(tag, None)
        }

        /// A runtime started by a device dev launch (ADR-8472): its agent server binds the launch's
        /// port and accepts the launch's token.
        pub(crate) fn start_with(tag: &str, dev: Option<regia_framework::dev_launch::DevLaunch>) -> Self {
            let project = regia_test_utils::unique_temp_dir(&format!("remote-world-{tag}"));
            std::fs::create_dir_all(&project).expect("project dir");
            std::fs::write(project.join("Regia.toml"), "[agent]\nseat='drive'\n").expect("Drive fixture");
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (thread_stop, thread_project) = (stop.clone(), project.clone());
            let thread = std::thread::spawn(move || {
                use regia_app::prelude::*;
                use regia_core::id::Guid;
                use regia_scene::prelude::{EntityGuid, Transform};
                // A game with the agent feature: its own server, advertised in its project.
                let mut app = App::new();
                app.add_plugins(MinimalPlugins);
                app.add_plugins(regia_scene::ScenePlugin);
                app.insert_resource(regia_agent::AgentSettings {
                    project_dir: Some(thread_project),
                });
                if let Some(dev) = dev {
                    app.insert_resource(dev);
                }
                app.add_plugins(regia_agent::AgentPlugin);
                app.finish_plugins();
                app.update();
                let mut permissions = regia_agent::AgentPermissions::default();
                permissions.config.rate_limit_per_second = 10_000;
                app.world_mut().insert_resource(permissions);
                let world = app.world_mut();
                let crate_entity = world
                    .spawn((
                        regia_scene::components::Name::new("Crate"),
                        Transform::from_translation(regia_core::math::Vec3::new(1.0, 0.0, 0.0)),
                        EntityGuid(Guid::from_u128(CRATE_GUID)),
                    ))
                    .id();
                world.spawn((
                    regia_scene::components::Name::new("Lamp"),
                    Transform::default(),
                    EntityGuid(Guid::new_random()),
                ));
                let dir = world
                    .get_resource::<regia_agent::AgentEndpoint>()
                    .map(|endpoint| endpoint.dir.clone());
                ready_tx.send(dir).expect("ready");
                // The runtime's frame loop: each update answers the queued requests.
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    app.update();
                    std::thread::yield_now();
                }
                let world = app.world();
                (
                    world
                        .get::<Transform>(crate_entity)
                        .map(|t| t.translation.to_array()),
                    world
                        .get::<regia_scene::components::Name>(crate_entity)
                        .map(|n| n.as_str().to_owned()),
                )
            });
            let dir = ready_rx
                .recv()
                .expect("the runtime starts")
                .expect("the runtime advertises its agent endpoint");
            Self {
                dir,
                project,
                stop,
                thread: Some(thread),
            }
        }

        /// Stops the runtime and answers the Crate's translation as its world has it.
        pub(crate) fn finish(self) -> Option<[f32; 3]> {
            self.finish_with_name().0
        }

        /// Stops the runtime and answers the Crate's translation and name as its world has them.
        pub(crate) fn finish_with_name(mut self) -> RuntimeEnd {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let out = self
                .thread
                .take()
                .and_then(|t| t.join().ok())
                .unwrap_or((None, None));
            std::fs::remove_dir_all(&self.project).ok();
            out
        }
    }

    impl Drop for HeadlessRuntime {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The path of translation component `axis` (0..3) inside `transform`'s JSON form, whichever
    /// form the reflect serializer gives a vector (an array or `{ x, y, z }`).
    pub(crate) fn axis_path(transform: &Value, axis: usize) -> String {
        if transform["translation"].is_array() {
            format!("translation/{axis}")
        } else {
            format!("translation/{}", ["x", "y", "z"][axis])
        }
    }

    /// ADR-8472 (P-302 device half): a game started by a device dev launch serves its agent on the
    /// launch's port with the launch's token; the editor reaches it through the host endpoint the
    /// device transport writes (here the forward is the identity: host and device share loopback)
    /// and lists its entities, and a connection with another token is refused.
    #[test]
    fn a_dev_launch_runtime_is_reached_with_the_handed_over_token() {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .expect("a free loopback port")
            .port();
        let token = crate::device_transport::new_launch_token();
        let dev = regia_framework::dev_launch::DevLaunch {
            agent: Some(regia_framework::dev_launch::DevAgent {
                port,
                token: token.clone(),
                host: None,
            }),
            ..Default::default()
        };
        let runtime = HeadlessRuntime::start_with("dev-launch", Some(dev));
        let (own, _) = regia_agent::endpoint::read(&runtime.dir).expect("the game's endpoint");
        assert_eq!(
            own.url,
            format!("ws://127.0.0.1:{port}"),
            "the launch's port is bound"
        );

        let host = regia_test_utils::unique_temp_dir("remote-world-device-host").join("agent-1");
        crate::device_transport::write_host_endpoint(&host, port, 4242, "dev.regia.test", &token)
            .expect("host endpoint");
        let mut world = World::new();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        let id = attach(&mut world, "Device game", host.clone());
        let state = call_method(&mut world, "editor.remote_select", json!({ "source": id })).expect("select");
        assert_eq!(state["connected"], json!(true), "{state}");
        let names: Vec<&str> = state["entities"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|r| r["name"].as_str()).collect())
            .unwrap_or_default();
        assert!(names.contains(&"Crate") && names.contains(&"Lamp"), "{state}");

        // Only the handed-over token opens it.
        let other = crate::device_transport::new_launch_token();
        assert!(regia_agent::client::Client::connect(&own.url, &other).is_err());
        assert!(regia_agent::client::Client::connect(&own.url, &token).is_ok());
        drop(world);
        let _ = runtime.finish();
        let _ = std::fs::remove_dir_all(host.parent().expect("parent"));
    }

    /// Acceptance (P-302): a headless launched runtime shows its entities in the remote Outliner,
    /// and a field set in the remote Inspector changes the runtime (read back through the protocol
    /// and from the runtime's own world).
    #[test]
    fn a_headless_runtime_shows_in_the_remote_outliner_and_takes_inspector_edits() {
        use crate::canvas_keys::test_input::{frame, labels_of};
        let runtime = HeadlessRuntime::start("acceptance");
        let mut world = World::new();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        let id = attach(&mut world, "Headless game", runtime.dir.clone());
        let listed = call_method(&mut world, "editor.remote_sources", json!({})).expect("sources");
        assert!(
            listed["sources"]
                .as_array()
                .is_some_and(|s| s.iter().any(|s| s["id"] == json!(id))),
            "{listed}"
        );
        let state = call_method(&mut world, "editor.remote_select", json!({ "source": id })).expect("select");
        assert_eq!(state["connected"], json!(true), "{state}");

        // The Outliner draws the runtime's entities (as accessible rows).
        let ctx = egui::Context::default();
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Outliner), Shown::Remote);
            });
        };
        frame(&ctx, [500.0, 600.0], vec![], &mut draw);
        let update = frame(&ctx, [500.0, 600.0], vec![], &mut draw);
        drop(draw);
        let labels = labels_of(&update, egui::accesskit::Role::Button);
        let all: Vec<String> = update
            .nodes
            .iter()
            .filter_map(|(_, n)| n.label().map(str::to_owned))
            .collect();
        assert!(
            labels.iter().chain(&all).any(|l| l == "Crate") && all.iter().any(|l| l == "Lamp"),
            "rows: {all:?}"
        );

        // Select Crate and set its translation through the Inspector's edit path.
        let crate_id = world
            .resource::<RemoteWorld>()
            .rows
            .iter()
            .find(|r| r.name.as_deref() == Some("Crate"))
            .map(|r| r.entity)
            .expect("Crate row");
        let state = call_method(
            &mut world,
            "editor.remote_select",
            json!({ "entities": [crate_id] }),
        )
        .expect("select entity");
        let transform = state["inspected"][0]["components"]["Transform"].clone();
        assert!(!transform.is_null(), "{state}");
        let path = axis_path(&transform, 1);
        let answer = call_method(
            &mut world,
            "editor.remote_set",
            json!({ "component": "Transform", "path": path, "value": 2.5 }),
        )
        .expect("set");
        assert_eq!(answer["applied"], json!(1), "{answer}");
        let back = &answer["values"][0]["value"];
        let mut read = back.clone();
        let y = field_mut(&mut read, &path_steps(&path)).cloned();
        assert_eq!(y, Some(json!(2.5)), "read back: {back}");
        assert_eq!(
            runtime.finish(),
            Some([1.0, 2.5, 0.0]),
            "the runtime's own world changed"
        );
    }

    /// Calls an editor method the way the agent dispatcher does (through `AgentExtension`).
    pub(crate) fn call_method(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        let mut extension = world
            .get_resource::<regia_agent::extension::AgentExtension>()
            .cloned()
            .unwrap_or_default();
        for (schema, handler) in methods().into_iter().chain(crate::live_link::methods()) {
            extension.register(schema, handler);
        }
        world.insert_resource(extension);
        let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
        let (_, handler) = extension
            .method(method)
            .unwrap_or_else(|| panic!("{method} is not registered"));
        handler(world, &params)
    }

    /// The keyboard path (accessibility bar): Tab reaches the source switch, and a remote row is
    /// selected with Enter, no pointer involved.
    #[test]
    fn keyboard_selects_a_remote_row() {
        use crate::canvas_keys::test_input::{frame, key};
        let (mut world, _rt, _id) = world_with_fake();
        refresh(&mut world, true);
        let ctx = egui::Context::default();
        let size = [500.0, 600.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Outliner), Shown::Remote);
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let mut on_row = false;
        for _ in 0..12 {
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Tab, egui::Modifiers::NONE)],
                &mut draw,
            );
            let update = frame(&ctx, size, vec![], &mut draw);
            if crate::canvas_keys::test_input::focused_name(&update).as_deref() == Some("Crate") {
                on_row = true;
                break;
            }
        }
        assert!(on_row, "Tab reaches the first remote row");
        frame(
            &ctx,
            size,
            vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        assert_eq!(
            world.resource::<RemoteWorld>().selection,
            vec![9],
            "Down then Enter selects Lamp"
        );
    }

    /// Every label and value text of `update`.
    fn texts(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
        update
            .nodes
            .iter()
            .flat_map(|(_, node)| [node.label(), node.value()])
            .flatten()
            .map(str::to_owned)
            .collect()
    }

    /// P-302 (item 3): while play runs, the Outliner and Inspector the shell draws (through the
    /// source switch) show and edit the in-process play world: the Outliner lists an entity only
    /// the play world has, and a number typed into the Inspector changes the play entity and leaves
    /// the edit world alone. Switching the source to Edit shows the edit world again.
    #[test]
    fn the_panels_show_and_edit_the_in_process_play_world() {
        use crate::canvas_keys::test_input::{frame, key, text};
        use crate::command::{EditorCommand as _, SpawnEntities};
        use regia_core::id::Guid;
        use regia_scene::prelude::{EntityGuid, Transform};
        let mut edit = crate::live_link::tests::edit_app();
        edit.world_mut()
            .insert_resource(crate::theme::ThemeTokens::regia_default());
        let guid = Guid::from_u128(CRATE_GUID);
        let mut spawn =
            SpawnEntities::new_entity(edit.world(), guid, "Crate", Transform::default()).expect("spawn");
        spawn.apply(edit.world_mut());
        let mut session = crate::pie::start_play(edit.world_mut(), None).expect("play starts");
        crate::pie::sync_status(edit.world_mut(), Some(&session));
        session
            .app
            .world_mut()
            .spawn(regia_scene::components::Name::new("Spawned in play"));
        let played = session
            .app
            .world_mut()
            .query::<(Entity, &EntityGuid)>()
            .iter(session.app.world())
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e)
            .expect("the play copy");
        let mut selection = crate::selection::Selection::default();
        selection.select(played, crate::selection::SelectMode::Replace);
        session.app.world_mut().insert_resource(selection);

        // The shell's Outliner and Inspector arms: the switch, then the panel on the world it names.
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let size = [700.0, 1200.0];
        let mut draw = |ui: &mut egui::Ui| {
            let (edit, play) = (edit.world_mut(), session.app.world_mut());
            egui::Panel::left("outliner").show(ui, |ui| match source_switch(ui, edit, Pane::Outliner) {
                Shown::Play => crate::outliner::outliner_panel(ui, play),
                Shown::Edit => crate::outliner::outliner_panel(ui, edit),
                Shown::Remote => {}
            });
            egui::CentralPanel::default().show(ui, |ui| match source_switch(ui, edit, Pane::Inspector) {
                Shown::Play => crate::inspector::inspector_panel(ui, play),
                Shown::Edit => crate::inspector::inspector_panel(ui, edit),
                Shown::Remote => {}
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        let shown = texts(&update);
        assert!(
            shown.iter().any(|t| t.contains("Spawned in play")),
            "the Outliner shows the play world: {shown:?}"
        );
        assert!(
            shown.iter().any(|t| t == "Transform"),
            "the Inspector shows the play entity: {shown:?}"
        );

        // Keyboard: Tab to the first number field of the Inspector, select its text, type, Enter.
        // Every field label is a Tab stop since 3216 (a frameless button) and every Outliner row
        // has its column toggles (3214), so the walk is longer than this test's first 60 presses;
        // the stops it passed are kept for the failure message.
        let mut on_number = false;
        let mut walked: Vec<String> = Vec::new();
        for _ in 0..240 {
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Tab, egui::Modifiers::NONE)],
                &mut draw,
            );
            let update = frame(&ctx, size, vec![], &mut draw);
            // A number field: a drag value, or the text field it turns into while typed in (the
            // Outliner's filter and the Name field hold no number).
            let focused = update
                .nodes
                .iter()
                .find(|(id, _)| *id == update.focus)
                .map(|(_, n)| n);
            let number = focused.is_some_and(|node| {
                node.role() == egui::accesskit::Role::SpinButton
                    || (node.role() == egui::accesskit::Role::TextInput
                        && node.value().is_some_and(|v| v.trim().parse::<f64>().is_ok()))
            });
            if number {
                on_number = true;
                break;
            }
            walked.push(focused.map_or_else(
                || "(none)".to_owned(),
                |node| format!("{:?} {:?}", node.role(), node.label().or(node.value())),
            ));
        }
        assert!(on_number, "Tab reaches an Inspector field; stops: {walked:?}");
        frame(
            &ctx,
            size,
            vec![key(egui::Key::A, egui::Modifiers::COMMAND)],
            &mut draw,
        );
        frame(&ctx, size, vec![text("5")], &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        let after = session
            .app
            .world()
            .get::<Transform>(played)
            .expect("transform")
            .translation;
        assert!(
            after.to_array().contains(&5.0),
            "the typed value reached the play entity: {after:?}"
        );
        let edit_entity = edit
            .world_mut()
            .query::<(Entity, &EntityGuid)>()
            .iter(edit.world())
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e)
            .expect("edit entity");
        assert_eq!(
            edit.world().get::<Transform>(edit_entity).expect("t").translation,
            regia_core::math::Vec3::ZERO,
            "the edit world is untouched"
        );

        // Source Edit: the Outliner shows the edit world (no play-only entity).
        select_source(edit.world_mut(), EDIT).expect("edit source");
        let mut draw = |ui: &mut egui::Ui| {
            let (edit, play) = (edit.world_mut(), session.app.world_mut());
            match source_switch(ui, edit, Pane::Outliner) {
                Shown::Play => crate::outliner::outliner_panel(ui, play),
                Shown::Edit => crate::outliner::outliner_panel(ui, edit),
                Shown::Remote => {}
            }
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        let shown = texts(&update);
        assert!(shown.iter().any(|t| t.contains("Crate")), "{shown:?}");
        assert!(!shown.iter().any(|t| t.contains("Spawned in play")), "{shown:?}");
        crate::pie::stop_play(session);
    }

    /// The labels of `update`'s nodes, top to bottom.
    fn rows_top_down(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
        let mut rows: Vec<(f64, String)> = update
            .nodes
            .iter()
            .filter_map(|(_, node)| Some((node.bounds()?.y0, node.label()?.to_owned())))
            .collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        rows.into_iter().map(|(_, label)| label).collect()
    }

    /// Acceptance (P-302 item 1): the remote Outliner is a tree. A child the runtime lists before
    /// its parent is drawn right under the parent, indented; the agent sees its parent and depth;
    /// Left on the parent's row hides the child, and that state is kept when the source changes
    /// and comes back.
    #[test]
    fn the_remote_outliner_shows_a_child_under_its_parent() {
        use crate::canvas_keys::test_input::{frame, key};
        let (mut world, rt, id) = world_with_fake();
        {
            let mut rt = rt.lock().expect("lock");
            rt.entities = vec![
                (3, "Wheel".into(), json!({ "translation": [0.0, 0.0, 0.0] })),
                (5, "Cart".into(), json!({ "translation": [0.0, 0.0, 0.0] })),
                (9, "Lamp".into(), json!({ "translation": [0.0, 0.0, 0.0] })),
            ];
            rt.parents = vec![(3, 5)];
        }
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        let state = call_method(&mut world, "editor.remote_select", json!({})).expect("read");
        let wheel = state["entities"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["entity"] == json!(3)).cloned())
            .unwrap_or(Value::Null);
        assert_eq!(wheel["parent"], json!(5), "the listing names the parent: {state}");
        assert_eq!(wheel["depth"], json!(1), "{state}");

        let ctx = egui::Context::default();
        let size = [500.0, 600.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Outliner), Shown::Remote);
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        let rows: Vec<String> = rows_top_down(&update)
            .into_iter()
            .filter(|l| ["Wheel", "Cart", "Lamp"].iter().any(|n| l.ends_with(n)))
            .collect();
        let at = |name: &str| rows.iter().position(|l| l.ends_with(name));
        assert_eq!(
            at("Wheel"),
            at("Cart").map(|c| c + 1),
            "the child is drawn right under its parent: {rows:?}"
        );
        let wheel_row = rows
            .iter()
            .find(|l| l.ends_with("Wheel"))
            .cloned()
            .unwrap_or_default();
        assert!(
            wheel_row.starts_with(char::is_whitespace),
            "the child row is indented: {wheel_row:?}"
        );

        // Keyboard: Tab to the parent's row, Left hides its children.
        let mut on_cart = false;
        for _ in 0..12 {
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Tab, egui::Modifiers::NONE)],
                &mut draw,
            );
            let update = frame(&ctx, size, vec![], &mut draw);
            if crate::canvas_keys::test_input::focused_name(&update).is_some_and(|n| n.ends_with("Cart")) {
                on_cart = true;
                break;
            }
        }
        assert!(on_cart, "Tab reaches the parent's row");
        frame(
            &ctx,
            size,
            vec![key(egui::Key::ArrowLeft, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        let rows = rows_top_down(&update);
        assert!(
            !rows.iter().any(|l| l.ends_with("Wheel")),
            "Left collapses the parent: {rows:?}"
        );
        // The expand state belongs to the source: kept across a switch away and back.
        select_source(&mut world, EDIT).expect("edit");
        select_source(&mut world, &id).expect("back");
        // The fake is not dialled from its directory: hand it over again.
        world
            .resource_mut::<RemoteWorld>()
            .set_transport(&id, Box::new(rt.clone()));
        let state = call_method(&mut world, "editor.remote_select", json!({})).expect("read");
        assert_eq!(state["collapsed"], json!([5]), "{state}");
        let state =
            call_method(&mut world, "editor.remote_select", json!({ "expand": [5] })).expect("expand");
        assert_eq!(state["collapsed"], json!([]), "{state}");
    }

    /// Acceptance (P-302 item 2): a text field of the remote Inspector is edited from the keyboard
    /// (Tab, Ctrl+A, type, Enter) and the launched game's entity takes the new text.
    #[test]
    fn a_text_field_edit_reaches_the_launched_game() {
        use crate::canvas_keys::test_input::{frame, key, text};
        let runtime = HeadlessRuntime::start("text-edit");
        let mut world = World::new();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        let id = attach(&mut world, "Headless game", runtime.dir.clone());
        call_method(&mut world, "editor.remote_select", json!({ "source": id })).expect("select");
        let crate_id = world
            .resource::<RemoteWorld>()
            .rows
            .iter()
            .find(|r| r.name.as_deref() == Some("Crate"))
            .map(|r| r.entity)
            .expect("Crate row");
        call_method(
            &mut world,
            "editor.remote_select",
            json!({ "entities": [crate_id] }),
        )
        .expect("entity");

        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let size = [600.0, 1200.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Inspector), Shown::Remote);
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let mut on_text = false;
        let mut walked = Vec::new();
        for _ in 0..80 {
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Tab, egui::Modifiers::NONE)],
                &mut draw,
            );
            let update = frame(&ctx, size, vec![], &mut draw);
            let focused = update
                .nodes
                .iter()
                .find(|(id, _)| *id == update.focus)
                .map(|(_, n)| n);
            if focused
                .is_some_and(|n| n.role() == egui::accesskit::Role::TextInput && n.value() == Some("Crate"))
            {
                on_text = true;
                break;
            }
            walked.push(focused.map(|n| format!("{:?} {:?}", n.role(), n.label())));
        }
        assert!(on_text, "Tab reaches the Name text field; stops: {walked:?}");
        frame(
            &ctx,
            size,
            vec![key(egui::Key::A, egui::Modifiers::COMMAND)],
            &mut draw,
        );
        frame(&ctx, size, vec![text("Barrel")], &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(&ctx, size, vec![], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        // A forced read waits behind the edit (one connection, calls in order).
        refresh(&mut world, true);
        let name = world
            .resource::<RemoteWorld>()
            .inspected
            .first()
            .and_then(|(_, c)| c.get("Name").cloned());
        assert_eq!(name, Some(json!("Barrel")), "read back through the protocol");
        assert_eq!(
            runtime.finish_with_name().1.as_deref(),
            Some("Barrel"),
            "the runtime's own world changed"
        );
    }

    /// Acceptance (P-303 item 4): dragging a number in the remote Inspector over several frames is
    /// one `scene.apply_edits` transaction, sent when the drag ends, carrying the final value.
    #[test]
    fn a_drag_is_one_remote_transaction() {
        use crate::canvas_keys::test_input::frame;
        let (mut world, rt, _id) = world_with_fake();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        select_entities(&mut world, &[5], false);
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let size = [600.0, 900.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Inspector), Shown::Remote);
            });
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        let spin = update
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == egui::accesskit::Role::SpinButton)
            .filter_map(|(_, n)| n.bounds())
            .min_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)))
            .expect("a number field");
        let at = egui::pos2(
            ((spin.x0 + spin.x1) / 2.0) as f32,
            ((spin.y0 + spin.y1) / 2.0) as f32,
        );
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        frame(&ctx, size, vec![egui::Event::PointerMoved(at)], &mut draw);
        frame(&ctx, size, vec![button(at, true)], &mut draw);
        for k in 1..=4 {
            frame(
                &ctx,
                size,
                vec![egui::Event::PointerMoved(at + egui::vec2(25.0 * k as f32, 0.0))],
                &mut draw,
            );
        }
        let end = at + egui::vec2(100.0, 0.0);
        frame(&ctx, size, vec![button(end, false)], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        refresh(&mut world, true);
        let rt = rt.lock().expect("lock");
        let edits = rt.calls.iter().filter(|c| *c == "scene.apply_edits").count();
        assert_eq!(edits, 1, "one transaction per drag gesture: {:?}", rt.calls);
        assert_ne!(
            rt.entities[0].2,
            json!({ "translation": [0.0, 1.0, 0.0] }),
            "the drag's value reached the runtime"
        );
    }

    /// The agent route of Show or hide children (the `remote.toggle_children` parity arm):
    /// `editor.remote_select { collapse }` then `{ expand }` on the edit source answers the
    /// current source's collapsed rows, with no runtime.
    #[test]
    fn toggle_children_route_answers_the_collapsed_rows() {
        let mut world = World::new();
        let out =
            call_method(&mut world, "editor.remote_select", json!({ "collapse": [7, 3] })).expect("collapse");
        assert_eq!(out["source"]["id"], json!(EDIT), "{out}");
        assert_eq!(out["collapsed"], json!([3, 7]), "{out}");
        let out = call_method(&mut world, "editor.remote_select", json!({ "expand": [7] })).expect("expand");
        assert_eq!(out["collapsed"], json!([3]), "{out}");
        let err = call_method(&mut world, "editor.remote_select", json!({ "collapse": "7" }))
            .expect_err("not an array");
        assert!(err.message.contains("collapse"), "{err:?}");
    }

    /// A runtime that holds every call until the test opens its gate (a 10 s safety cap releases it
    /// and marks the call as released by the cap).
    struct GatedRuntime {
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        started: Arc<std::sync::atomic::AtomicUsize>,
        capped: Arc<AtomicBool>,
    }

    impl RemoteTransport for GatedRuntime {
        fn call(&mut self, _method: &str, _params: Value) -> Result<Value, RemoteError> {
            self.started.fetch_add(1, Ordering::SeqCst);
            let (lock, wake) = &*self.gate;
            let mut open = lock
                .lock()
                .map_err(|_| RemoteError::Connection("poisoned".into()))?;
            while !*open {
                let (next, timeout) = wake
                    .wait_timeout(open, Duration::from_secs(10))
                    .map_err(|_| RemoteError::Connection("poisoned".into()))?;
                open = next;
                if timeout.timed_out() {
                    self.capped.store(true, Ordering::SeqCst);
                    break;
                }
            }
            Ok(json!({ "entities": [] }))
        }
    }

    /// Item 4: remote calls run off the editor thread. While the runtime holds a call, the panel's
    /// frame still returns (the call is not released by the cap), and the queue takes at most
    /// `QUEUE_DEPTH` waiting jobs.
    #[test]
    fn a_slow_runtime_does_not_hold_the_editor_frame() {
        use crate::canvas_keys::test_input::frame;
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let capped = Arc::new(AtomicBool::new(false));
        let mut world = World::new();
        world.insert_resource(crate::theme::ThemeTokens::regia_default());
        let dir = std::env::temp_dir().join("regia-remote-world-gated-never-read");
        let id = attach(&mut world, "Slow game", dir.clone());
        select_source(&mut world, &id).expect("listed");
        world.resource_mut::<RemoteWorld>().set_transport(
            &id,
            Box::new(GatedRuntime {
                gate: gate.clone(),
                started: started.clone(),
                capped: capped.clone(),
            }),
        );
        let ctx = egui::Context::default();
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert_eq!(source_switch(ui, &mut world, Pane::Outliner), Shown::Remote);
            });
        };
        frame(&ctx, [500.0, 600.0], vec![], &mut draw);
        frame(&ctx, [500.0, 600.0], vec![], &mut draw);
        drop(draw);
        // The read the panel queued is held by the runtime: wait until its thread has taken it.
        while started.load(Ordering::SeqCst) == 0 && !capped.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        assert!(
            !capped.load(Ordering::SeqCst),
            "the frames returned while the runtime held the call (it was not released by the cap)"
        );
        // The thread is busy with the held read: the queue takes QUEUE_DEPTH more jobs, then refuses.
        {
            let mut remote = world.resource_mut::<RemoteWorld>();
            let job =
                || -> Job { Box::new(|_transport: &mut dyn RemoteTransport| -> Answer { Box::new(()) }) };
            for k in 0..QUEUE_DEPTH {
                assert!(
                    remote.try_queue(&dir, JobKind::Call, job()).is_ok(),
                    "job {k} queued"
                );
            }
            assert_eq!(
                remote.try_queue(&dir, JobKind::Call, job()),
                Err(QueueError::Full)
            );
        }
        // Open the gate: everything drains.
        {
            let (lock, wake) = &*gate;
            *lock.lock().expect("gate") = true;
            wake.notify_all();
        }
        refresh(&mut world, true);
        assert!(!capped.load(Ordering::SeqCst));
        assert_eq!(world.resource::<RemoteWorld>().error, None);
    }

    /// The tree order: children right under their parent, depth-first in listing order; a collapsed
    /// row hides its whole subtree; a row whose parent is not listed is a root; a cycle shows at
    /// the root instead of vanishing.
    #[test]
    fn tree_order_nests_collapses_and_survives_bad_listings() {
        let row = |entity: u64, parent: Option<u64>| RemoteRow {
            entity,
            name: Some(format!("e{entity}")),
            kind: None,
            parent,
        };
        // 4 under 2 under 1; 3 under 1; 9's parent is not listed; 7 and 8 are each other's parent.
        let rows = vec![
            row(4, Some(2)),
            row(1, None),
            row(2, Some(1)),
            row(3, Some(1)),
            row(9, Some(100)),
            row(7, Some(8)),
            row(8, Some(7)),
        ];
        let order = |collapsed: &[u64]| -> Vec<(u64, usize)> {
            let set: BTreeSet<u64> = collapsed.iter().copied().collect();
            tree_order(&rows, Some(&set))
                .into_iter()
                .map(|(i, depth, _)| (rows[i].entity, depth))
                .collect()
        };
        assert_eq!(
            order(&[]),
            vec![(1, 0), (2, 1), (4, 2), (3, 1), (9, 0), (7, 0), (8, 0)]
        );
        assert_eq!(order(&[2]), vec![(1, 0), (2, 1), (3, 1), (9, 0), (7, 0), (8, 0)]);
        assert_eq!(order(&[1]), vec![(1, 0), (9, 0), (7, 0), (8, 0)]);
        let kids: Vec<bool> = tree_order(&rows, None).into_iter().map(|(_, _, k)| k).collect();
        assert_eq!(kids, vec![true, true, false, false, false, true, true]);
    }
}
