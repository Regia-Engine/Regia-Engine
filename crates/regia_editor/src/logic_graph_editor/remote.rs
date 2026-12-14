// SPDX-License-Identifier: MPL-2.0
//! Debugging the logic graphs of a game the editor launched as its own process (spec 102 § 9,
//! ADR-13195): breakpoints, pause / resume / step, the live view, the Watch list and the hover
//! values work there as they do in play-in-editor, in every build profile of the game.
//!
//! A launched game with the agent feature serves `regia_agent` on loopback and advertises it in
//! its launch agent directory. A worker thread owns the connection and runs one round trip per job:
//! the writes the editor queued (`logic.debug` lists, a `logic.control` op), then `logic.list` (the
//! graphs, their definition fingerprints and debug lists) and `logic.status` of the watched graph
//! (with its scopes while Live is on or the graph is paused). The pump never blocks: it hands the
//! worker the next job only after the previous one answered, so at most one round trip is in
//! flight and the editor frame pays for a channel poll.
//!
//! A remote graph "runs the open file" when its fingerprint equals the open document's or the last
//! saved definition's (`LogicGraphDef::fingerprint`); the open file's breakpoints go to those graphs
//! only, merged with the entries other agents set, as in play-in-editor.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};

use regia_ai::logic::LogicWorldBlackboards;
use regia_ai::{BbValue, Blackboard};
use serde_json::{Value, json};

use super::{LiveControl, LiveView, LogicEditor, breakpoints, watch};
use crate::remote_world::{RemoteError, RemoteTransport, connect_agent_dir};

/// Editor pumps to wait before dialing again after a failed connection.
pub const REDIAL_PUMPS: u32 = 30;

/// Where the Logic Graph panel's debugger looks for running graphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DebugTarget {
    /// The play-in-editor world while a session runs, else the running standalone launch.
    #[default]
    Auto,
    /// The play-in-editor world only.
    Play,
    /// A game launched as its own process only (the running standalone launch, or the agent
    /// directory set with `editor.logic_debug_target { dir }`).
    Launch,
}

impl DebugTarget {
    /// Every target, in menu order.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Play, Self::Launch];

    /// The target's protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Play => "play",
            Self::Launch => "launch",
        }
    }

    /// The target a protocol name means.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }
}

/// One graph of the remote game, as `logic.list` answers it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteGraph {
    /// The graph entity (bits, in the game's world).
    pub entity: u64,
    /// Its definition's fingerprint (16 hex digits).
    pub fingerprint: String,
    /// Its rules, in evaluation order.
    pub rules: Vec<String>,
    /// Whether it runs (started, not paused).
    pub running: bool,
    /// Whether it is paused.
    pub paused: bool,
    /// Its tick count.
    pub ticks: u64,
    /// Its `logic.debug` rule breakpoints.
    pub pause_on_rule: Vec<String>,
    /// Its `logic.debug` event breakpoints.
    pub pause_on_event: Vec<String>,
}

impl RemoteGraph {
    fn from_json(row: &Value) -> Option<Self> {
        let names = |v: &Value| -> Vec<String> {
            v.as_array()
                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        Some(Self {
            entity: row.get("entity")?.as_u64()?,
            fingerprint: row.get("fingerprint")?.as_str()?.to_string(),
            rules: names(&row["rules"]),
            running: row["running"].as_bool().unwrap_or(false),
            paused: row["paused"].as_bool().unwrap_or(false),
            ticks: row["ticks"].as_u64().unwrap_or(0),
            pause_on_rule: names(&row["debug"]["pause_on_rule"]),
            pause_on_event: names(&row["debug"]["pause_on_event"]),
        })
    }
}

/// One round trip of the worker.
struct Job {
    /// The game's agent directory.
    dir: PathBuf,
    /// Calls to make first, in order (`logic.debug`, `logic.control`).
    writes: Vec<(&'static str, Value)>,
    /// The graph the editor watches (`None`: pick the first that runs the open file, else the first).
    preferred: Option<u64>,
    /// The fingerprints that mean "runs the open file".
    fingerprints: Vec<String>,
    /// Read the watched graph's scopes even while it runs (the Watch list's Live toggle).
    live: bool,
}

/// What a round trip answered.
struct Answer {
    /// The directory the job went to.
    dir: PathBuf,
    /// The first failed write (`code`-like text), when one failed.
    write_error: Option<String>,
    /// The graphs, or why they could not be read.
    graphs: Result<Vec<RemoteGraph>, RemoteError>,
    /// The watched graph and its `logic.status` (with `scopes` when read).
    status: Option<(u64, Value)>,
}

/// The worker's half: one connection, redialed when the directory changes or the connection drops.
fn worker(jobs: Receiver<Job>, answers: SyncSender<Answer>) {
    let mut conn: Option<(PathBuf, Box<dyn RemoteTransport>)> = None;
    while let Ok(job) = jobs.recv() {
        let answer = round_trip(&mut conn, job);
        // A gone receiver means `detach` ran: keep draining so its queued cleanup job still
        // reaches the game; the loop ends when the job sender drops.
        let _ = answers.send(answer);
    }
}

fn round_trip(conn: &mut Option<(PathBuf, Box<dyn RemoteTransport>)>, job: Job) -> Answer {
    let failed = |dir: PathBuf, e: RemoteError| Answer {
        dir,
        write_error: None,
        graphs: Err(e),
        status: None,
    };
    if conn.as_ref().is_none_or(|(dir, _)| *dir != job.dir) {
        *conn = None;
        match connect_agent_dir(&job.dir) {
            Ok(t) => *conn = Some((job.dir.clone(), Box::new(t))),
            Err(e) => return failed(job.dir, e),
        }
    }
    let Some((_, transport)) = conn.as_mut() else {
        return failed(job.dir, RemoteError::Connection("not connected".into()));
    };
    let mut write_error = None;
    for (method, params) in job.writes {
        match transport.call(method, params) {
            Ok(_) => {}
            Err(RemoteError::Refused(e)) => {
                write_error.get_or_insert_with(|| format!("{method}: {e}"));
            }
            Err(e @ RemoteError::Connection(_)) => {
                *conn = None;
                return failed(job.dir, e);
            }
        }
    }
    let graphs = match transport.call("logic.list", json!({})) {
        Ok(v) => v["graphs"]
            .as_array()
            .map(|rows| rows.iter().filter_map(RemoteGraph::from_json).collect::<Vec<_>>())
            .unwrap_or_default(),
        Err(e) => {
            if matches!(e, RemoteError::Connection(_)) {
                *conn = None;
            }
            return Answer {
                write_error,
                ..failed(job.dir, e)
            };
        }
    };
    let watched = pick_watch(&graphs, job.preferred, &job.fingerprints);
    let mut status = None;
    if let Some(bits) = watched {
        let read = |transport: &mut Box<dyn RemoteTransport>, scopes: bool| {
            transport.call("logic.status", json!({ "entity": bits, "scopes": scopes }))
        };
        let mut answer = read(transport, job.live);
        // A paused graph's scopes are always read: the Watch list and hover values show them.
        if let Ok(v) = &answer
            && !job.live
            && v["paused"].as_bool() == Some(true)
        {
            answer = read(transport, true);
        }
        match answer {
            Ok(v) => status = Some((bits, v)),
            Err(e @ RemoteError::Connection(_)) => {
                *conn = None;
                return failed(job.dir, e);
            }
            // The graph left the world between the two calls: the next round trip lists it gone.
            Err(RemoteError::Refused(_)) => {}
        }
    }
    Answer {
        dir: job.dir,
        write_error,
        graphs: Ok(graphs),
        status,
    }
}

/// The graph to watch: `preferred` while it is listed, else the first that runs the open file,
/// else the first.
fn pick_watch(graphs: &[RemoteGraph], preferred: Option<u64>, fingerprints: &[String]) -> Option<u64> {
    preferred
        .filter(|p| graphs.iter().any(|g| g.entity == *p))
        .or_else(|| {
            graphs
                .iter()
                .find(|g| fingerprints.contains(&g.fingerprint))
                .map(|g| g.entity)
        })
        .or_else(|| graphs.first().map(|g| g.entity))
}

/// The panel debugger's connection to a launched game (inside [`LogicEditor`]).
#[derive(Default)]
pub struct RemoteDebug {
    /// Where the debugger looks for running graphs.
    pub target: DebugTarget,
    /// An agent directory set by `editor.logic_debug_target { dir }` (overrides the launcher's).
    pub dir_override: Option<PathBuf>,
    /// The agent directory the debugger talks to now (`None`: not attached to a launched game).
    pub dir: Option<PathBuf>,
    /// Whether the last round trip reached the game.
    pub connected: bool,
    /// Why the last round trip or write failed.
    pub error: Option<String>,
    /// The game's graphs, as last listed.
    pub graphs: Vec<RemoteGraph>,
    /// Round trips answered so far.
    pub answers: u64,
    /// The breakpoint lists the editor added to each remote graph (bits).
    applied: BTreeMap<u64, (Vec<String>, Vec<String>)>,
    /// The worker's job queue and answer channel (`None`: no worker).
    worker: Option<(SyncSender<Job>, Mutex<Receiver<Answer>>)>,
    /// Whether a job is out.
    in_flight: bool,
    /// An answer received by [`RemoteDebug::wait`] and not handled yet.
    ready: Option<Answer>,
    /// Pumps to skip before the next dial after a failed connection.
    redial_in: u32,
    /// The open document's fingerprints, keyed by revision and save count.
    fingerprints: Option<((u64, u64), Vec<String>)>,
}

impl std::fmt::Debug for RemoteDebug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteDebug")
            .field("target", &self.target)
            .field("dir", &self.dir)
            .field("connected", &self.connected)
            .field("error", &self.error)
            .field("graphs", &self.graphs.len())
            .finish_non_exhaustive()
    }
}

impl RemoteDebug {
    /// The agent directory the target resolves to now: the override, else the running standalone
    /// launch's (`launch`: the launcher's answer for this editor world). `None` for `play`, and for
    /// `auto` while a play-in-editor session runs.
    #[must_use]
    pub fn resolve(&self, pie: bool, launch: Option<PathBuf>) -> Option<PathBuf> {
        match self.target {
            DebugTarget::Play => None,
            DebugTarget::Auto if pie => None,
            DebugTarget::Auto | DebugTarget::Launch => self.dir_override.clone().or(launch),
        }
    }

    /// Detaches from the launched game: the breakpoints the editor put there are taken out (best
    /// effort, on the worker's way out) and the remote state is cleared.
    pub fn detach(&mut self) {
        if let (Some(dir), Some((jobs, _))) = (self.dir.take(), self.worker.as_ref())
            && !self.applied.is_empty()
        {
            let writes = self
                .graphs
                .iter()
                .filter_map(|g| {
                    let before = self.applied.get(&g.entity)?;
                    let (mut rules, mut events) = (g.pause_on_rule.clone(), g.pause_on_event.clone());
                    super::merge_lists(&mut rules, &before.0, &[]);
                    super::merge_lists(&mut events, &before.1, &[]);
                    Some((
                        "logic.debug",
                        json!({ "entity": g.entity, "pause_on_rule": rules, "pause_on_event": events }),
                    ))
                })
                .collect();
            let _ = jobs.try_send(Job {
                dir,
                writes,
                preferred: None,
                fingerprints: Vec::new(),
                live: false,
            });
        }
        // Dropping the queue ends the worker once it ran what it holds.
        self.worker = None;
        self.in_flight = false;
        self.ready = None;
        self.dir = None;
        self.connected = false;
        self.graphs.clear();
        self.applied.clear();
        self.redial_in = 0;
    }

    /// Whether the debugger is attached to a launched game.
    #[must_use]
    pub fn attached(&self) -> bool {
        self.dir.is_some()
    }

    /// Blocks until the round trip in flight answers, at most `timeout` (tests and agent calls that
    /// need the answer before they go on). Whether an answer is ready for the next pump.
    pub fn wait(&mut self, timeout: std::time::Duration) -> bool {
        if self.ready.is_some() {
            return true;
        }
        if !self.in_flight {
            return false;
        }
        let Some((_, answers)) = self.worker.as_ref() else {
            return false;
        };
        let received = match answers.lock() {
            Ok(rx) => rx.recv_timeout(timeout),
            Err(_) => Err(RecvTimeoutError::Disconnected),
        };
        match received {
            Ok(answer) => {
                self.ready = Some(answer);
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => {
                self.worker = None;
                self.in_flight = false;
                false
            }
        }
    }

    fn take_answer(&mut self) -> Option<Answer> {
        if let Some(answer) = self.ready.take() {
            return Some(answer);
        }
        let (_, answers) = self.worker.as_ref()?;
        let received = answers.lock().ok()?.try_recv();
        match received {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.worker = None;
                self.in_flight = false;
                None
            }
        }
    }

    fn send(&mut self, job: Job) {
        if self.worker.is_none() {
            let (jobs_tx, jobs_rx) = std::sync::mpsc::sync_channel::<Job>(1);
            let (answers_tx, answers_rx) = std::sync::mpsc::sync_channel::<Answer>(1);
            let spawned = std::thread::Builder::new()
                .name("logic-remote-debug".into())
                .spawn(move || worker(jobs_rx, answers_tx));
            if let Err(e) = spawned {
                self.error = Some(format!("could not start the debugger thread: {e}"));
                return;
            }
            self.worker = Some((jobs_tx, Mutex::new(answers_rx)));
        }
        let Some((jobs, _)) = self.worker.as_ref() else {
            return;
        };
        match jobs.try_send(job) {
            Ok(()) => self.in_flight = true,
            Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => self.worker = None,
        }
    }
}

/// The fingerprints of the open document and of its last saved definition (cached per revision
/// and save).
pub(super) fn fingerprints(editor: &mut LogicEditor) -> Vec<String> {
    let key = (editor.revision, editor.saves);
    if let Some((k, prints)) = &editor.remote.fingerprints
        && *k == key
    {
        return prints.clone();
    }
    let mut prints = vec![format!("{:016x}", editor.doc.to_def().fingerprint())];
    if let Some(saved) = &editor.saved {
        let saved = format!("{:016x}", saved.fingerprint());
        if !prints.contains(&saved) {
            prints.push(saved);
        }
    }
    editor.remote.fingerprints = Some((key, prints.clone()));
    prints
}

/// One editor frame against the launched game at `dir`: handles the answer of the round trip in
/// flight, then (when none is out) sends the next one with the writes the editor queued.
pub(super) fn pump(editor: &mut LogicEditor, dir: PathBuf, root: &Path) {
    let _span = tracing::debug_span!(target: "regia_editor", "logic_editor_remote_pump").entered();
    if editor.remote.dir.as_ref() != Some(&dir) {
        editor.remote.detach();
        editor.remote.dir = Some(dir.clone());
        editor.step_fire = None;
        editor.pulse.clear();
    }
    if let Some(answer) = editor.remote.take_answer() {
        editor.remote.in_flight = false;
        if answer.dir == dir {
            handle(editor, answer);
        }
    }
    if editor.remote.in_flight {
        return;
    }
    if editor.remote.redial_in > 0 {
        editor.remote.redial_in -= 1;
        return;
    }
    let prints = fingerprints(editor);
    let mut writes = Vec::new();
    // A pause / resume / step of the watched graph. A Step to the next fired rule pauses on every
    // rule of that graph, so its debug lists go out before the resume.
    let control = editor.pending_control.take();
    let watched = editor.live.as_ref().map(|l| l.entity);
    if control == Some(LiveControl::StepToFire) {
        editor.step_fire = watched;
    }
    let key = super::breakpoint_key(editor, root);
    let graphs = std::mem::take(&mut editor.remote.graphs);
    editor
        .remote
        .applied
        .retain(|bits, _| graphs.iter().any(|g| g.entity == *bits));
    for g in &graphs {
        let uses = prints.contains(&g.fingerprint);
        let wanted = super::wanted_lists(
            editor,
            |name| g.rules.iter().any(|r| r == name),
            || g.rules.clone(),
            g.entity,
            uses,
            key.as_deref(),
        );
        let before = editor.remote.applied.get(&g.entity).cloned().unwrap_or_default();
        if wanted == before {
            continue;
        }
        let (mut rules, mut events) = (g.pause_on_rule.clone(), g.pause_on_event.clone());
        super::merge_lists(&mut rules, &before.0, &wanted.0);
        super::merge_lists(&mut events, &before.1, &wanted.1);
        writes.push((
            "logic.debug",
            json!({ "entity": g.entity, "pause_on_rule": rules, "pause_on_event": events }),
        ));
        if wanted.0.is_empty() && wanted.1.is_empty() {
            editor.remote.applied.remove(&g.entity);
        } else {
            editor.remote.applied.insert(g.entity, wanted);
        }
    }
    editor.remote.graphs = graphs;
    if let (Some(control), Some(bits)) = (control, watched) {
        let op = match control {
            LiveControl::Pause => "pause",
            LiveControl::Step => "step",
            LiveControl::Resume | LiveControl::StepToFire => "resume",
        };
        writes.push(("logic.control", json!({ "entity": bits, "op": op })));
    }
    let job = Job {
        dir,
        writes,
        preferred: editor.watch,
        fingerprints: prints,
        live: editor.watches.live,
    };
    editor.remote.send(job);
}

/// Applies a round trip's answer to the live view, the breakpoint hits, the Watch list's snapshot
/// and the wire pulses.
fn handle(editor: &mut LogicEditor, answer: Answer) {
    editor.remote.answers += 1;
    let graphs = match answer.graphs {
        Ok(graphs) => graphs,
        Err(e) => {
            editor.remote.connected = false;
            editor.remote.error = Some(e.to_string());
            editor.remote.graphs.clear();
            editor.remote.applied.clear();
            editor.remote.redial_in = REDIAL_PUMPS;
            editor.agents.clear();
            editor.live = None;
            editor.breakpoints.hits.clear();
            drop_snapshot(editor);
            editor.pulse.clear();
            return;
        }
    };
    editor.remote.connected = true;
    editor.remote.error = answer.write_error;
    editor.agents = graphs.iter().map(|g| g.entity).collect();
    // A Step to the next fired rule ends once its graph paused (a rule fired) or left the world.
    if let Some(bits) = editor.step_fire
        && graphs.iter().find(|g| g.entity == bits).is_none_or(|g| g.paused)
    {
        editor.step_fire = None;
    }
    let prints = fingerprints(editor);
    let (live, hits, snapshot) = match &answer.status {
        Some((bits, status)) => {
            let graph = graphs.iter().find(|g| g.entity == *bits);
            let current = graph.is_some_and(|g| prints.first() == Some(&g.fingerprint));
            let (live, hits) = live_view(*bits, status, current);
            let snapshot = status
                .get("scopes")
                .map(|scopes| snapshot_of(*bits, status, scopes));
            (Some(live), hits, snapshot)
        }
        None => (None, Vec::new(), None),
    };
    editor.remote.graphs = graphs;
    editor.breakpoints.hits = hits;
    let paused = live.as_ref().is_some_and(|l| !l.running);
    let entity = live.as_ref().map(|l| l.entity);
    editor.live = live;
    match snapshot {
        Some(snapshot) => {
            editor.watches.snapshot = Some(snapshot);
            editor.watches.refreshes += 1;
            editor.watches.recompute(&editor.doc);
        }
        None => {
            // A snapshot of another graph, or of a pause that ended, no longer answers.
            if editor
                .watches
                .snapshot
                .as_ref()
                .is_some_and(|s| Some(s.entity) != entity || (s.paused && !paused))
            {
                drop_snapshot(editor);
            }
        }
    }
    if entity.is_some() {
        super::pulse_frame(editor);
    } else {
        editor.pulse.clear();
    }
}

fn drop_snapshot(editor: &mut LogicEditor) {
    if editor.watches.snapshot.take().is_some() {
        editor.watches.recompute(&editor.doc);
    }
}

/// The live view and breakpoint hits of a remote `logic.status` answer.
fn live_view(bits: u64, status: &Value, matches_document: bool) -> (LiveView, Vec<String>) {
    let trace: Vec<String> = status["trace"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let paused = status["paused"].as_bool().unwrap_or(false);
    let mut live = LiveView {
        entity: bits,
        running: status["running"].as_bool().unwrap_or(false) && !paused,
        ticks: status["ticks"].as_u64().unwrap_or(0),
        matches_document,
        ..LiveView::default()
    };
    super::activity(&trace, &mut live);
    let hits = breakpoints::hits_of(&trace, live.activity_tick);
    live.fires = status["rules"]
        .as_array()
        .map(|rules| {
            rules
                .iter()
                .filter_map(|r| Some((r["name"].as_str()?.to_string(), r["fires"].as_u64()?)))
                .collect()
        })
        .unwrap_or_default();
    let text = |map: &Value| -> Vec<(String, String)> {
        map.as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| {
                        let shown = bb_value(v).map_or_else(|| v.to_string(), |b| format!("{b:?}"));
                        (k.clone(), shown)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    // The uncapped scopes when they were read, else the status's capped lists.
    match status.get("scopes") {
        Some(scopes) => {
            live.locals = text(&scopes["locals"]);
            live.entity_vars = text(&scopes["entity"]);
            live.world_vars = scopes["boards"]
                .as_object()
                .map(|boards| {
                    boards
                        .iter()
                        .flat_map(|(board, values)| {
                            text(values)
                                .into_iter()
                                .map(move |(k, v)| (format!("{board}/{k}"), v))
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        None => {
            live.locals = text(&status["locals"]);
            live.world_vars = text(&status["world"]);
        }
    }
    (live, hits)
}

/// A value as the agent protocol carries it (`logic.status` scopes): bool, integer, number, string,
/// `[x, y, z]` or `{ "entity": bits }`; `None` for anything else.
fn bb_value(value: &Value) -> Option<BbValue> {
    Some(match value {
        Value::Bool(b) => BbValue::Bool(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => BbValue::Int(i),
            None => BbValue::Float(Some(n.as_f64()? as f32).filter(|f| f.is_finite())?),
        },
        Value::String(s) => BbValue::String(s.clone()),
        Value::Array(items) if items.len() == 3 => {
            let c = |i: usize| items[i].as_f64().map(|v| v as f32).filter(|v| v.is_finite());
            BbValue::Vec3(regia_core::math::Vec3::new(c(0)?, c(1)?, c(2)?))
        }
        Value::Object(map) if map.len() == 1 => BbValue::Entity(map.get("entity")?.as_u64()?),
        _ => return None,
    })
}

/// A JSON map of values as a blackboard (values the agent protocol cannot carry are left out).
fn board_of(map: &Value) -> Blackboard {
    let mut board = Blackboard::new();
    if let Some(map) = map.as_object() {
        for (k, v) in map {
            if let Some(value) = bb_value(v) {
                board.insert(k.clone(), value);
            }
        }
    }
    board
}

/// The Watch list's scope snapshot of a remote `logic.status { scopes: true }` answer.
fn snapshot_of(bits: u64, status: &Value, scopes: &Value) -> watch::ScopeSnapshot {
    let mut boards = LogicWorldBlackboards::default();
    if let Some(map) = scopes["boards"].as_object() {
        for (name, values) in map {
            boards.boards.insert(name.clone(), board_of(values));
        }
    }
    watch::ScopeSnapshot {
        entity: bits,
        ticks: status["ticks"].as_u64().unwrap_or(0),
        paused: status["paused"].as_bool().unwrap_or(false),
        world_names: scopes["world"]
            .as_array()
            .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        locals: board_of(&scopes["locals"]),
        entity_vars: board_of(&scopes["entity"]),
        boards,
    }
}
