// SPDX-License-Identifier: MPL-2.0
//! User-configured hosted agents (P-368–370, ADR-7844).
//!
//! The editor starts no service: commands are explicit argument vectors, launched in the
//! project with inherited user privileges. Each gets a private scoped token in its environment.
//! Stdout is bounded JSON lines (`message`, `plan`, `question`, or `usage`); stdin carries user
//! messages, mode changes and plan decisions. Requests use the ordinary agent protocol and
//! dispatcher. A `usage` line is display only (ADR-16400): it never bills and never stops the editor.
//!
//! Propose mode stages live `editor.*` edits in a queue (P-369, ADR-8375): each is held with its
//! parameters and a preview until the owner approves (all or per item) or rejects; approved calls
//! run in order through the dispatcher as one undo entry.
//!
//! The queue is saved next to the session's history (`<history>.staged.json`, ADR-13115) on every
//! change, kept when the session stops, and restored as a stopped session when the project is
//! opened again. Entity ids change between editor runs, so a saved call keeps the guid of each
//! entity its parameters name and finds the entity again by guid at approval.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use regia_agent::protocol::{PERMISSION_DENIED, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_agent::scope::{ToolScope, ToolTokens};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_LINE: usize = 16384;
const MAX_TEXT: usize = 8192;
const MAX_MESSAGES: usize = 256;
const MAX_SESSIONS: usize = 16;
const MAX_STEPS: usize = 32;
/// Most calls one session may hold staged; also bounds one approval's dispatcher work.
const MAX_STAGED: usize = 32;
/// The guard's private staging signal. The tick turns it into a `staged` reply; no caller sees it.
const STAGE_SIGNAL: &str = "session_stage_signal";
/// The key of a parameter placeholder for the entity an earlier staged call creates:
/// `{"staged_ref": <staged_id>}` (KI-ED-112, ADR-10216).
const STAGED_REF: &str = "staged_ref";
/// The saved-queue file next to a session's `.jsonl` history.
const STAGED_SUFFIX: &str = ".staged.json";
/// Largest saved queue or history file a restore reads; also bounds new queue writes.
const MAX_SAVED_BYTES: u64 = 8 * 1024 * 1024;
/// Editor calls that manage history or replace the world: they cannot run inside the approval's
/// undo group (`undo_agent::transaction_guard` refuses them while a transaction is open), so
/// Propose refuses them instead of staging them.
const UNSTAGEABLE: &[&str] = &[
    "editor.transaction_begin",
    "editor.transaction_commit",
    "editor.transaction_abort",
    "editor.save_level",
    "editor.save",
    "editor.save_all",
    "editor.save_prefab",
    "editor.undo",
    "editor.redo",
    "editor.history_jump",
    "editor.undo_to",
    "editor.tables_panel_undo",
    "editor.vehicle_tuning_undo",
    "editor.vehicle_tuning_redo",
    "editor.open_level",
    "editor.open_project",
    "editor.new_project",
    "editor.open_prefab",
    "editor.close_prefab",
    "editor.placed_edit",
    "editor.recovery_restore",
    "editor.history_markers",
    "editor.agent_turn",
    "editor.command",
    "editor.menu_invoke",
];

/// Per-session permissions, always intersected with the project's permissions.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Only the Read permission class.
    #[default]
    Ask,
    /// File edits go through `review.propose`; live `editor.*` edits are staged for approval.
    Propose,
    /// The project's normal permissions.
    Act,
}

impl Mode {
    /// User-facing mode label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask only",
            Self::Propose => "Propose",
            Self::Act => "Act",
        }
    }
}

/// An executable and its arguments from Preferences; never interpreted by a shell.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCommand {
    /// Display name (unique in the command list).
    pub name: String,
    /// Executable followed by arguments. Credentials belong in the external agent's environment.
    pub command: Vec<String>,
}

pub(crate) fn error(code: &str, message: &str) -> RpcError {
    RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        code,
        message,
        "See book/agents/agent-panel.md",
    )
}

fn denied(code: &str, message: &str) -> RpcError {
    RpcError::new(
        PERMISSION_DENIED,
        code,
        message,
        "Use the Agent panel to review the session mode and plan",
    )
}

/// Parses and validates the configured command list. Empty text disables hosting.
pub fn commands(world: &World) -> Result<Vec<AgentCommand>, RpcError> {
    let text = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map(|p| p.text("agents.commands")) // l10n: verbatim
        .unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let commands: Vec<AgentCommand> = serde_json::from_str(&text).map_err(|_| {
        error(
            "session_bad_commands",
            "Agent commands must be a JSON list of named argument vectors",
        )
    })?;
    let mut names = std::collections::BTreeSet::new();
    if commands.len() > MAX_SESSIONS {
        return Err(error(
            "session_bad_commands",
            "At most 16 agent commands are allowed",
        ));
    }
    for command in &commands {
        if command.name.trim().is_empty()
            || command.name.len() > 128
            || command.name.chars().any(char::is_control)
            || !names.insert(&command.name)
            || command.command.is_empty()
            || command.command.len() > 64
            || command.command[0].is_empty()
            || command.command.iter().any(|a| a.contains('\0'))
        {
            return Err(error(
                "session_bad_commands",
                "Each command needs a unique name and a nonempty executable",
            ));
        }
        if command.command.iter().any(|arg| sensitive(arg)) {
            return Err(error(
                "session_credentials",
                "Keep credentials in the external agent's environment, not command arguments",
            ));
        }
    }
    Ok(commands)
}

/// Text shown in the panel and stored in its history; mode is captured when the entry arrives.
#[derive(Clone, Serialize)]
pub(crate) struct Message {
    pub mode: Mode,
    pub role: &'static str,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
}

#[derive(Clone, Serialize)]
pub(crate) struct Plan {
    pub steps: Vec<String>,
    pub approved: bool,
    pub revision: u64,
}

/// One live editor call a Propose session staged: run only when the owner approves it.
#[derive(Clone)]
pub(crate) struct Staged {
    id: u64,
    method: String,
    params: Value,
    /// The calling scope, so an approved call keeps the session's identity, audit and provenance.
    scope: Arc<ToolScope>,
    /// `{summary, permission, touches}`, redacted for display.
    preview: Value,
    /// The parameters as redacted display text.
    params_text: String,
    /// `(entity id, guid)` of each entity the parameters named when the call was staged, so a
    /// restored call finds the same entities after a restart.
    guids: Vec<(u64, u128)>,
    /// Restored from a saved queue: its entity ids are from an earlier run and are remapped by
    /// guid when it is approved.
    restored: bool,
}

impl Staged {
    /// The id the panel and `items` use.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    fn snapshot(&self) -> Value {
        json!({"id": self.id, "method": self.method, "params": self.params_text, "preview": self.preview,
            "restored": self.restored})
    }
    fn saved(&self) -> SavedCall {
        SavedCall {
            id: self.id,
            method: self.method.clone(),
            params: self.params.clone(),
            entities: self
                .guids
                .iter()
                .map(|(id, guid)| SavedEntity {
                    id: *id,
                    guid: regia_core::id::Guid(*guid).to_string(),
                })
                .collect(),
            preview: self.preview.clone(),
            state: "pending".into(),
        }
    }
}

/// A session's saved staged queue (`<history>.staged.json`, ADR-13115).
#[derive(Deserialize, Serialize)]
struct SavedQueue {
    format_version: u32,
    agent: String,
    mode: Mode,
    next_staged: u64,
    calls: Vec<SavedCall>,
}

/// One saved staged call; `state` is `pending` (decided calls leave the queue and the file).
#[derive(Deserialize, Serialize)]
struct SavedCall {
    id: u64,
    method: String,
    params: Value,
    #[serde(default)]
    entities: Vec<SavedEntity>,
    preview: Value,
    state: String,
}

/// An entity a saved call names: its id in the run that staged it and its guid.
#[derive(Deserialize, Serialize)]
struct SavedEntity {
    id: u64,
    guid: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Output {
    Message { text: String },
    Question { text: String },
    Plan { steps: Vec<String> },
    Accepts { kinds: Vec<String> },
    TurnEnd,
}

enum ChildEvent {
    Output(Output),
    /// A valid `accepts` line. The tick records the kind names for diagnostics, project brief,
    /// and playtest checklist.
    Accepts(Vec<String>),
    Usage(crate::agent_usage::UsageReport),
    /// `kind` was `usage` but the line did not parse. Stops the session, as a bad plan does.
    BadUsage,
    End,
    Fault,
}
enum WriteTask {
    Input(Vec<u8>),
    History,
}

struct Process {
    child: Child,
    group: Option<regia_platform::child_bind::ChildGroup>,
    input: Option<mpsc::SyncSender<WriteTask>>,
    events: Mutex<mpsc::Receiver<ChildEvent>>,
    threads: Vec<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
    latest_history: Arc<Mutex<Option<Vec<u8>>>>,
}

impl Process {
    fn stop(&mut self) {
        // Match launch.rs: kill the group before reaping its leader (no PID reuse window).
        #[cfg(unix)]
        {
            let _ = regia_platform::child_bind::kill_process_group(self.child.id());
        }
        self.group.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.input.take();
        // Readers use try_send, so a full event queue cannot keep shutdown waiting on the UI.
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Session {
    id: u64,
    name: String,
    mode: Mode,
    token: String,
    process: Option<Process>,
    external: Option<regia_agent::server::ConnectionLease>,
    follows_seat: bool,
    allowed_while_off: bool,
    off_notified: bool,
    messages: VecDeque<Message>,
    plan: Option<Plan>,
    history: PathBuf,
    root: PathBuf,
    history_error: bool,
    history_dirty: bool,
    secrets: Vec<String>,
    /// The last drain stopped at its bound, so stdout may still hold a plan. Requests from this
    /// session wait until the backlog is read, so a plan always closes the gate before dispatch.
    output_backlog: bool,
    /// Propose-mode editor calls awaiting the owner, oldest first; saved on every change.
    staged: Vec<Staged>,
    /// The id the next staged call gets.
    next_staged: u64,
    attention: bool,
    notification: bool,
    /// Restored from a saved queue after a restart (never had a process in this run).
    restored: bool,
    /// Reported tokens and decimal costs for this session (ADR-16400).
    usage: crate::agent_usage::SessionUsage,
}

impl Session {
    /// A hosted process is running or an outside connection is open.
    fn is_live(&self) -> bool {
        self.process.is_some() || self.external.as_ref().is_some_and(|c| c.is_open())
    }

    fn effective_mode(&self, seat: regia_agent::seat::Seat) -> Mode {
        if self.follows_seat && self.external.is_some() {
            if seat == regia_agent::seat::Seat::Drive {
                Mode::Act
            } else {
                Mode::Propose
            }
        } else if seat != regia_agent::seat::Seat::Drive && self.mode == Mode::Act {
            Mode::Propose
        } else {
            self.mode
        }
    }

    fn snapshot(&self, budget_text: &str) -> Value {
        let usage = self.usage.snapshot_fields(budget_text);
        json!({"id": self.id, "name": self.name, "mode": self.mode,
            "running": self.is_live(),
            "restored": self.restored,
            "attention": self.attention || !self.staged.is_empty(), "messages": self.messages,
            "plan": self.plan, "history": self.history.to_string_lossy(), "history_error": self.history_error,
            "usage": usage.usage, "budget_closed": usage.budget_closed,
            "usage_reported": usage.reported, "usage_summary": usage.summary, "usage_days": usage.days,
            "staged": self.staged.iter().map(Staged::snapshot).collect::<Vec<_>>()})
    }
    fn redact(&self, text: &str) -> String {
        if sensitive(text)
            || self
                .secrets
                .iter()
                .any(|secret| secret.len() < 8 && text.contains(secret))
        {
            return "[credential-bearing text omitted]".into();
        }
        let mut text = text.to_string();
        for secret in &self.secrets {
            text = text.replace(secret, "[redacted]");
        }
        // A restored session has no token; replacing "" would insert the marker everywhere.
        if self.token.is_empty() {
            return text;
        }
        text.replace(&self.token, "[redacted]")
    }
    fn record(&mut self, role: &'static str, text: &str) {
        self.record_with_turn(role, text, None);
    }
    fn record_with_turn(&mut self, role: &'static str, text: &str, turn: Option<u64>) {
        self.messages.push_back(Message {
            mode: self.mode,
            role,
            text: self.redact(text),
            turn,
        });
        while self.messages.len() > MAX_MESSAGES {
            self.messages.pop_front();
        }
        self.history_dirty = true;
    }
    fn flush_history(&mut self) {
        if !self.history_dirty {
            return;
        }
        self.history_dirty = false;
        let Some(bytes) = self.history_bytes() else {
            self.history_error = true;
            return;
        };
        if let Some(process) = &self.process {
            match process.latest_history.lock() {
                Ok(mut latest) => *latest = Some(bytes),
                Err(_) => {
                    self.history_error = true;
                    return;
                }
            }
            // Coalesce snapshots: even a full input queue writes the newest snapshot when
            // its next item completes. Never queue 32 copies of a large transcript.
            if self.queue(WriteTask::History).is_err() {
                self.history_error = true;
            }
        }
    }
    fn history_bytes(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        for message in &self.messages {
            if serde_json::to_writer(
                &mut bytes,
                &json!({"format_version":1, "session": self.id, "agent": self.name, "message": message}),
            )
            .is_err()
            {
                return None;
            }
            bytes.push(b'\n');
        }
        for row in self.usage.history_rows(self.id, &self.name) {
            if serde_json::to_writer(&mut bytes, &row).is_err() {
                return None;
            }
            bytes.push(b'\n');
        }
        Some(bytes)
    }
    /// Serializes the queue, optionally including a candidate, within the restore byte budget.
    fn staged_bytes(&self, extra: Option<&Staged>, next_staged: u64) -> std::io::Result<Vec<u8>> {
        let _span = tracing::trace_span!(
            "agent_sessions_staged_bytes",
            calls = self.staged.len() + usize::from(extra.is_some())
        )
        .entered();
        let queue = SavedQueue {
            format_version: 1,
            agent: self.name.clone(),
            mode: self.mode,
            next_staged,
            calls: self.staged.iter().chain(extra).map(Staged::saved).collect(),
        };
        let bytes = serde_json::to_vec(&queue).map_err(std::io::Error::other)?;
        if bytes.len() as u64 > MAX_SAVED_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "saved staged queue exceeds the restore byte limit",
            ));
        }
        Ok(bytes)
    }

    /// Saves the staged queue next to the history, or removes the file once the queue is empty.
    /// Runs only when the queue changes (a call staged, decided, or the session stopped).
    fn save_staged(&mut self) {
        let _span = tracing::trace_span!("agent_sessions_save_staged", calls = self.staged.len()).entered();
        // An outside connection has no history file, so its queue ends with the editor.
        if self.history.as_os_str().is_empty() {
            return;
        }
        let path = staged_path(&self.history);
        let result = if self.staged.is_empty() {
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        } else {
            self.staged_bytes(None, self.next_staged)
                .and_then(|bytes| write_history(&path, &bytes))
        };
        if result.is_err() {
            self.history_error = true;
        }
    }
    /// Ends the session from the editor's side: an outside connection is closed, and its queued
    /// requests are refused.
    fn stop(&mut self) {
        if let Some(connection) = &self.external {
            connection.disconnect();
        }
        self.end();
    }
    /// Ends the session without revoking an outside connection, so the requests a client queued
    /// before it left still run.
    fn end(&mut self) {
        self.attention = true;
        self.notification = true;
        let was_process = self.process.take().is_some();
        let was_running = self.external.take().is_some() || was_process;
        self.output_backlog = false;
        // Staged calls outlive the agent: the owner can still approve or reject them, also
        // after a restart (the queue file is restored with the project).
        if was_running && !self.staged.is_empty() {
            let count = self.staged.len();
            self.record("system", &format!("Kept {count} staged calls for review"));
        }
        self.history_error = false;
        crate::agent_diag_push::clear_accepts(self.id);
        self.save_staged();
        self.history_dirty = false;
        // Workers have joined: flush the newest bounded snapshot even if their queue filled.
        if self.history.as_os_str().is_empty() {
            return;
        }
        if let Some(bytes) = self.history_bytes() {
            self.history_error |= write_history(&self.history, &bytes).is_err();
        } else {
            self.history_error = true;
        }
    }
    fn queue(&self, task: WriteTask) -> Result<(), RpcError> {
        let sender = self
            .process
            .as_ref()
            .and_then(|p| p.input.as_ref())
            .ok_or_else(|| error("session_stopped", "The agent is stopped"))?;
        sender
            .try_send(task)
            .map_err(|_| error("session_busy", "The agent's input queue is full or closed"))
    }
    fn send(&self, value: Value) -> Result<(), RpcError> {
        let mut bytes =
            serde_json::to_vec(&value).map_err(|_| error("session_io", "Cannot encode agent input"))?;
        bytes.push(b'\n');
        self.queue(WriteTask::Input(bytes))
    }
}

/// Hosted children and their private protocol listener. No listener exists until Start.
#[derive(Resource, Default)]
pub struct AgentSessions {
    sessions: BTreeMap<u64, Session>,
    tokens: ToolTokens,
    server: Option<regia_agent::server::ScopedServer>,
    wake: Option<regia_agent::server::WakeHook>,
    /// A request taken from the inbox whose session still had unread stdout. It is dispatched
    /// first on a later tick, keeping the inbox order.
    held: Option<regia_agent::scope::ScopedInbound>,
    /// The project root whose saved staged queues were last restored; restoring runs once per
    /// opened project.
    restored: Option<PathBuf>,
}

impl AgentSessions {
    /// Constructs an empty session store with a test wake callback.
    #[cfg(test)]
    pub(crate) fn with_wake_for_test(wake: regia_agent::server::WakeHook) -> Self {
        Self {
            sessions: BTreeMap::new(),
            tokens: ToolTokens::default(),
            server: None,
            wake: Some(wake),
            held: None,
            restored: None,
        }
    }
}

impl Drop for AgentSessions {
    fn drop(&mut self) {
        self.tokens.revoke_all();
        for session in self.sessions.values_mut() {
            session.stop();
        }
    }
}

/// Installs an event-loop wake callback; closed or idle panels do not poll or repaint.
pub fn set_wake(world: &mut World, ctx: &egui::Context) {
    let ctx = ctx.clone();
    let wake = world
        .get_resource::<crate::spacemouse::SpaceMouseWaker>()
        .map(|waker| Arc::clone(&waker.0));
    let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
    if sessions.wake.is_none() {
        sessions.wake = wake;
    }
    if sessions.wake.is_none() {
        sessions.wake = Some(Arc::new(move || ctx.request_repaint()));
    }
}

pub(crate) fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "bearer ",
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "access-token",
        "password",
        "secret=",
        "token=",
        "sk-",
        "ghp_",
        "github_pat_",
    ]
    .iter()
    .any(|part| lower.contains(part))
}

fn notify(
    events: &mpsc::SyncSender<ChildEvent>,
    event: ChildEvent,
    wake: &Option<regia_agent::server::WakeHook>,
    failed: &AtomicBool,
) {
    if events.try_send(event).is_err() {
        failed.store(true, Ordering::Release);
    }
    if let Some(wake) = wake {
        wake();
    }
}

/// Writes a private session file (history or saved queue) through a new temporary sibling and a
/// rename, so a reader never sees half a file.
fn write_history(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    // A failed create_new never follows or removes an unexpected file or symlink.
    let mut file = options.open(&tmp)?;
    let result = file.write_all(bytes);
    drop(file);
    let result = result.and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The saved staged queue that belongs to a `.jsonl` history file.
fn staged_path(history: &Path) -> PathBuf {
    history.with_extension(&STAGED_SUFFIX[1..])
}

/// Environment values that look like credentials, redacted from everything a session shows.
fn env_secrets() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(key, value)| {
            !value.is_empty() && {
                let key = key.to_ascii_lowercase();
                ["token", "secret", "password", "api_key"]
                    .iter()
                    .any(|part| key.contains(part))
            }
        })
        .map(|(_, value)| value)
        .collect()
}

fn spawn(
    command: &AgentCommand,
    root: &Path,
    url: &str,
    token: &str,
    id: u64,
    history: &Path,
    wake: Option<regia_agent::server::WakeHook>,
) -> Result<Process, RpcError> {
    let mut cmd = regia_core::program::command_at(&command.command[0]);
    cmd.args(&command.command[1..])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env(regia_agent::scope::ENDPOINT_ENV, url)
        .env(regia_agent::scope::TOKEN_ENV, token)
        .env(regia_agent::scope::ID_ENV, format!("agent-session-{id}"))
        .env("REGIA_AGENT_LINE_PROTOCOL", "1")
        .env_remove("REGIA_AUTOMATION_TOKEN")
        .env_remove("REGIA_AUTOMATION_METHODS");
    if let Some(brief) = regia_agent::project_brief::brief_env_path(root) {
        cmd.env("REGIA_PROJECT_BRIEF", brief);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    regia_platform::child_bind::bind_to_parent(&mut cmd);
    let group = regia_platform::child_bind::ChildGroup::new();
    let spawned = group
        .spawn(&mut cmd)
        .map_err(|_| error("session_spawn", "Cannot start the configured agent executable"))?;
    let (event_tx, event_rx) = mpsc::sync_channel(64);
    let mut process = Process {
        child: spawned.child,
        group: Some(group),
        input: None,
        events: Mutex::new(event_rx),
        threads: Vec::new(),
        failed: Arc::new(AtomicBool::new(false)),
        latest_history: Arc::new(Mutex::new(None)),
    };
    if spawned.outside.is_some() {
        return Err(error(
            "session_spawn",
            "Cannot bind the agent to the editor's process group",
        ));
    }
    let Some(mut stdin) = process.child.stdin.take() else {
        return Err(error("session_spawn", "No agent input pipe"));
    };
    let Some(stdout) = process.child.stdout.take() else {
        return Err(error("session_spawn", "No agent output pipe"));
    };
    let (input, tasks) = mpsc::sync_channel(32);
    process.input = Some(input);
    let path = history.to_path_buf();
    let writer_events = event_tx.clone();
    let writer_failed = Arc::clone(&process.failed);
    let reader_failed = Arc::clone(&process.failed);
    let writer_wake = wake.clone();
    let latest_history = Arc::clone(&process.latest_history);
    process.threads.push(
        std::thread::Builder::new()
            .name("regia-agent-input".into())
            .spawn(move || {
                for task in tasks {
                    let result = match task {
                        WriteTask::Input(bytes) => stdin.write_all(&bytes).and_then(|()| stdin.flush()),
                        WriteTask::History => Ok(()),
                    };
                    if result.is_err() {
                        notify(&writer_events, ChildEvent::Fault, &writer_wake, &writer_failed);
                    }
                    let bytes = latest_history.lock().ok().and_then(|mut latest| latest.take());
                    if let Some(bytes) = bytes
                        && write_history(&path, &bytes).is_err()
                    {
                        notify(&writer_events, ChildEvent::Fault, &writer_wake, &writer_failed);
                    }
                }
            })
            .map_err(|_| error("session_spawn", "Cannot start the agent input worker"))?,
    );
    process.threads.push(
        std::thread::Builder::new()
            .name("regia-agent-output".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = Vec::new();
                    match reader
                        .by_ref()
                        .take((MAX_LINE + 1) as u64)
                        .read_until(b'\n', &mut line)
                    {
                        Ok(0) => {
                            notify(&event_tx, ChildEvent::End, &wake, &reader_failed);
                            break;
                        }
                        Ok(_) if line.len() <= MAX_LINE => {
                            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) {
                                match crate::agent_diag_push::classify_line(&value) {
                                    crate::agent_diag_push::AcceptsLine::Valid(kinds) => {
                                        notify(&event_tx, ChildEvent::Accepts(kinds), &wake, &reader_failed);
                                        continue;
                                    }
                                    crate::agent_diag_push::AcceptsLine::Invalid => {
                                        notify(&event_tx, ChildEvent::Fault, &wake, &reader_failed);
                                        break;
                                    }
                                    crate::agent_diag_push::AcceptsLine::NotAccepts => {}
                                }
                            }
                            match crate::agent_usage::classify_line(&line) {
                                crate::agent_usage::LineClass::Usage(report) => {
                                    notify(&event_tx, ChildEvent::Usage(report), &wake, &reader_failed);
                                    continue;
                                }
                                crate::agent_usage::LineClass::Malformed => {
                                    notify(&event_tx, ChildEvent::BadUsage, &wake, &reader_failed);
                                    break;
                                }
                                crate::agent_usage::LineClass::NotUsage => {}
                            }
                            match serde_json::from_slice::<Output>(&line) {
                                Ok(output) => {
                                    notify(&event_tx, ChildEvent::Output(output), &wake, &reader_failed);
                                }
                                Err(_) => match crate::project_brief::classify_child_line(&line) {
                                    crate::project_brief::ChildLine::Accepts(kinds) => {
                                        notify(&event_tx, ChildEvent::Accepts(kinds), &wake, &reader_failed);
                                    }
                                    crate::project_brief::ChildLine::Fault => {
                                        notify(&event_tx, ChildEvent::Fault, &wake, &reader_failed);
                                        break;
                                    }
                                    crate::project_brief::ChildLine::Ignore => {
                                        let bad_turn_end = serde_json::from_slice::<Value>(&line)
                                            .ok()
                                            .is_some_and(|v| v["kind"].as_str() == Some("turn_end"));
                                        if bad_turn_end {
                                            notify(&event_tx, ChildEvent::Fault, &wake, &reader_failed);
                                            break;
                                        }
                                    }
                                },
                            }
                        }
                        _ => {
                            notify(&event_tx, ChildEvent::Fault, &wake, &reader_failed);
                            break;
                        }
                    }
                }
            })
            .map_err(|_| error("session_spawn", "Cannot start the agent output worker"))?,
    );
    Ok(process)
}

fn session_budget_text(world: &World) -> String {
    world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map(|prefs| prefs.text("agents.session_budget")) // l10n: verbatim
        .unwrap_or_default()
}

/// Closes non-read calls once the session budget is reached. Read stays open, and the
/// editor's own UI does not go through this gate.
fn budget_refusal(method: &MethodSchema, budget_closed: bool) -> Result<(), RpcError> {
    if budget_closed && method.permission != Permission::Read {
        return Err(denied(
            "session_budget_reached",
            "This session's reported cost reached the session budget. The editor still works. Continue in the Agent panel to allow more edits, or Stop the agent. This does not stop spending outside the protocol.",
        ));
    }
    Ok(())
}

fn start(world: &mut World, name: &str, mode: Mode) -> Result<Value, RpcError> {
    let budget_text = session_budget_text(world);
    let seat = regia_agent::seat::current(world);
    if seat == regia_agent::seat::Seat::Off {
        return Err(regia_agent::seat::error(
            "seat_off",
            "The project assistant seat is off",
        ));
    }
    let mode = if seat == regia_agent::seat::Seat::Assist && mode == Mode::Act {
        Mode::Propose
    } else {
        mode
    };
    let command = commands(world)?
        .into_iter()
        .find(|c| c.name == name)
        .ok_or_else(|| {
            error(
                "session_not_configured",
                "Configure this agent command in Preferences first",
            )
        })?;
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| error("session_no_project", "Open a project before starting an agent"))?;
    let wake = world
        .get_resource::<crate::spacemouse::SpaceMouseWaker>()
        .map(|waker| Arc::clone(&waker.0));
    let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
    if sessions.wake.is_none() {
        sessions.wake = wake;
    }
    if sessions.sessions.len() >= MAX_SESSIONS {
        // Prefer a stopped session with nothing staged; an evicted queue stays saved on disk.
        let old = sessions
            .sessions
            .iter()
            .find(|(_, s)| !s.is_live() && s.staged.is_empty())
            .or_else(|| sessions.sessions.iter().find(|(_, s)| !s.is_live()))
            .map(|(id, _)| *id);
        if let Some(id) = old {
            sessions.sessions.remove(&id);
            crate::agent_turns::remove_session(world, id);
            sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
        } else {
            return Err(error("session_limit", "Stop an agent before starting another"));
        }
    }
    if sessions.server.is_none() {
        sessions.server = Some(
            regia_agent::server::start_hosted(sessions.tokens.clone(), sessions.wake.clone())
                .map_err(|_| error("session_io", "Cannot start the private loopback listener"))?,
        );
    }
    let Some(server) = &sessions.server else {
        return Err(error("session_io", "No session listener"));
    };
    let url = format!("ws://{}", server.addr);
    let (token, scope) = sessions.tokens.issue(ToolScope::new(
        format!("hosted-agent:{}", command.name),
        [
            Permission::Read,
            Permission::EditScene,
            Permission::Assets,
            Permission::Play,
        ],
        vec!["*".into()],
    ));
    let id = scope.id;
    let relative = format!(
        ".regia/agent_sessions/{}-{}-{id}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis())
    );
    let history = match regia_core::project_path::resolve_write(&root, &relative) {
        Ok(path) => path,
        Err(_) => {
            sessions.tokens.revoke(id);
            return Err(error(
                "session_io",
                "The agent history path is outside the project",
            ));
        }
    };
    let result = (|| {
        if let Some(parent) = history.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|_| error("session_io", "Cannot create agent history directory"))?;
        }
        // Reserve the path without following an existing file or symlink.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&history)
            .map_err(|_| error("session_io", "Cannot create agent history file"))?;
        spawn(&command, &root, &url, &token, id, &history, sessions.wake.clone())
    })();
    let process = match result {
        Ok(p) => p,
        Err(e) => {
            sessions.tokens.revoke(id);
            return Err(e);
        }
    };
    let secrets = env_secrets();
    let mut session = Session {
        id,
        name: command.name,
        mode,
        token,
        process: Some(process),
        external: None,
        follows_seat: false,
        allowed_while_off: false,
        off_notified: false,
        messages: VecDeque::new(),
        plan: None,
        history,
        root,
        history_error: false,
        history_dirty: false,
        secrets,
        output_backlog: false,
        staged: Vec::new(),
        next_staged: 1,
        attention: false,
        notification: false,
        restored: false,
        usage: crate::agent_usage::SessionUsage::default(),
    };
    if let Err(error) = session.send(json!({"kind":"mode", "mode":mode})) {
        sessions.tokens.revoke(id);
        return Err(error);
    }
    session.record("system", "Agent started");
    session.flush_history();
    let mut answer = session.snapshot(&budget_text);
    sessions.sessions.insert(id, session);
    crate::agent_turns::enrich_session_snapshot(world, id, &mut answer);
    Ok(answer)
}

fn parse_mode(value: &Value) -> Result<Mode, RpcError> {
    serde_json::from_value(value.clone())
        .map_err(|_| error("session_bad_mode", "Mode is ask, propose, or act"))
}

/// Runs an Agent panel operation; also the registered protocol handler.
pub fn agent_sessions(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let budget_text = session_budget_text(world);
    let action = params.get("action").and_then(Value::as_str).unwrap_or("list");
    // A hosted child or scoped tool cannot raise its own permissions or approve its own plan.
    if action != "list"
        && (regia_agent::scope::current_caller(world).is_some()
            || world.contains_resource::<regia_agent::seat::AssistantContext>())
    {
        return Err(denied(
            "session_owner_only",
            "Hosted agents cannot control agent sessions",
        ));
    }
    if action == "list" {
        let seat = regia_agent::seat::current(world);
        let configured: Vec<String> = commands(world)?.into_iter().map(|c| c.name).collect();
        let mut rows: Vec<(u64, Value)> = world
            .get_resource::<AgentSessions>()
            .map(|s| {
                s.sessions
                    .iter()
                    .map(|(sid, session)| {
                        let mut value = session.snapshot(&budget_text);
                        value["mode"] = json!(session.effective_mode(seat));
                        (*sid, value)
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (sid, row) in &mut rows {
            crate::agent_turns::enrich_session_snapshot(world, *sid, row);
        }
        let rows: Vec<Value> = rows.into_iter().map(|(_, r)| r).collect();
        return Ok(json!({"commands":configured, "sessions":rows}));
    }
    if action == "start" {
        let name = params
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| error("session_bad_commands", "command is a configured name"))?;
        let mode = params
            .get("mode")
            .map(parse_mode)
            .transpose()?
            .unwrap_or_default();
        return start(world, name, mode);
    }
    let id = params
        .get("session")
        .and_then(Value::as_u64)
        .ok_or_else(|| error("session_not_found", "session is a session id"))?;
    if action == "acknowledge" {
        let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
        let session = sessions
            .sessions
            .get_mut(&id)
            .ok_or_else(|| error("session_not_found", "No such agent session"))?;
        session.attention = false;
        session.notification = false;
        let mut snap = session.snapshot(&budget_text);
        crate::agent_turns::enrich_session_snapshot(world, id, &mut snap);
        return Ok(snap);
    }
    if action == "continue_budget" {
        let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
        let session = sessions
            .sessions
            .get_mut(&id)
            .ok_or_else(|| error("session_not_found", "No such agent session"))?;
        session.usage.acknowledge();
        session.attention = false;
        session.record(
            "system",
            "Session budget continued. A later reported cost at or over the budget closes edits again. Spending outside the protocol is not stopped.",
        );
        session.flush_history();
        let mut snap = session.snapshot(&budget_text);
        crate::agent_turns::enrich_session_snapshot(world, id, &mut snap);
        return Ok(snap);
    }
    if action == "staged" {
        let mut snap = decide_staged(world, id, params)?;
        crate::agent_turns::enrich_session_snapshot(world, id, &mut snap);
        return Ok(snap);
    }
    // Preview runs the chosen calls and aborts; the queue stays (ADR-16409).
    if action == "staged_preview" {
        return crate::agent_staged_preview::staged_preview(world, id, params);
    }
    if action == "undo_turn" {
        return crate::agent_turns::undo_turn(world, id, params);
    }
    if action == "retry_turn" {
        return crate::agent_turns::retry_turn(world, id, params);
    }
    // Check if an approved plan should create an automatic marker before opening the turn.
    let plan_mark_step =
        if action == "send" && params.get("approve_plan").and_then(Value::as_bool) == Some(true) {
            world
                .get_resource::<AgentSessions>()
                .and_then(|s| s.sessions.get(&id))
                .and_then(|s| s.plan.as_ref())
                .filter(|p| !p.approved)
                .and_then(|p| p.steps.first().cloned())
        } else {
            None
        };
    let mut turn_event: Option<Result<String, bool>> = None;
    let seat = regia_agent::seat::current(world);
    let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
    let tokens = sessions.tokens.clone();
    let session = sessions
        .sessions
        .get_mut(&id)
        .ok_or_else(|| error("session_not_found", "No such agent session"))?;
    match action {
        "stop" => {
            session.record("system", "Agent stopped");
            tokens.revoke(id);
            session.stop();
            turn_event = Some(Err(true));
        }
        "send" => {
            if let Some(approve) = params.get("approve_plan") {
                let approve = approve
                    .as_bool()
                    .ok_or_else(|| error("session_bad_plan", "approve_plan is a boolean"))?;
                let plan = session
                    .plan
                    .as_ref()
                    .ok_or_else(|| error("session_bad_plan", "No plan is waiting"))?;
                if plan.approved {
                    return Err(error("session_bad_plan", "This plan was already approved"));
                }
                let prompt = plan
                    .steps
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "Plan approved".to_string());
                session.send(json!({"kind":"plan_decision", "approved":approve, "mode":session.mode}))?;
                if approve && let Some(plan) = &mut session.plan {
                    plan.approved = true;
                }
                // Rejection stays locked until a replacement plan is approved.
                if approve {
                    turn_event = Some(Ok(prompt));
                } else {
                    session.record("user", "Plan rejected");
                }
            } else {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty() && t.len() <= MAX_TEXT)
                    .ok_or_else(|| error("session_bad_message", "text must hold 1..8192 bytes"))?;
                session.send(json!({"kind":"message", "text":text, "mode":session.mode}))?;
                turn_event = Some(Ok(text.to_string()));
            }
        }
        "mode" => {
            let mode = params
                .get("mode")
                .ok_or_else(|| error("session_bad_mode", "mode is required"))
                .and_then(parse_mode)?;
            let mode = if seat != regia_agent::seat::Seat::Drive && mode == Mode::Act {
                Mode::Propose
            } else {
                mode
            };
            if session.process.is_some() {
                session.send(json!({"kind":"mode", "mode":mode}))?;
            }
            session.mode = mode;
            session.follows_seat = false;
            // Switching modes never approves a pending plan.
            session.record("system", mode.label());
        }
        _ => {
            return Err(error(
                "session_bad_action",
                "action is list, start, stop, send, mode, staged, staged_preview, acknowledge, continue_budget, undo_turn, or retry_turn",
            ));
        }
    }
    let is_plan_approval = params.get("approve_plan").and_then(Value::as_bool) == Some(true);
    session.flush_history();
    if let Some(first_step) = plan_mark_step {
        crate::history_markers::maybe_mark_before_plan(world, &first_step);
    }
    match turn_event {
        Some(Ok(prompt)) => {
            let turn = crate::agent_turns::begin_hosted_turn(world, id, &prompt);
            let mut sessions = world.resource_mut::<AgentSessions>();
            if let Some(session) = sessions.sessions.get_mut(&id) {
                let shown = if is_plan_approval {
                    "Plan approved"
                } else {
                    prompt.as_str()
                };
                session.record_with_turn("user", shown, Some(turn));
                session.flush_history();
            }
        }
        Some(Err(interrupted)) => {
            crate::agent_turns::close_hosted_turn(world, id, interrupted);
        }
        None => {}
    }
    let mut snap = world
        .resource::<AgentSessions>()
        .sessions
        .get(&id)
        .map(|s| s.snapshot(&budget_text))
        .ok_or_else(|| error("session_not_found", "No such agent session"))?;
    crate::agent_turns::enrich_session_snapshot(world, id, &mut snap);
    Ok(snap)
}

/// Whether a Propose session's call to `name` is staged instead of refused: a synchronous
/// `editor.*` method beyond the Read class that can run inside one undo group.
fn stageable(world: &World, name: &str) -> bool {
    name.starts_with("editor.")
        && name != "editor.agent_sessions"
        && name != "agent.panel"
        && !UNSTAGEABLE.contains(&name)
        && world
            .get_resource::<regia_agent::extension::AgentExtension>()
            .and_then(|ext| ext.method(name))
            .is_some_and(|(method, _)| {
                matches!(method.permission, Permission::EditScene | Permission::Assets)
            })
}

/// Parameter keys whose values name entities (ids) or project files (paths) in editor methods.
const ENTITY_KEYS: &[&str] = &[
    "entity", "entities", "parent", "target", "targets", "root", "roots", "source", "child",
];
const PATH_KEYS: &[&str] = &["path", "paths", "asset", "assets", "file", "level", "prefab"];

/// What a staged call would touch, from its schema and parameters, without running it.
fn preview(world: &World, method: &MethodSchema, params: &Value) -> Value {
    let summary = method
        .description
        .split(". ")
        .next()
        .unwrap_or(method.description)
        .trim_end_matches('.');
    let mut touches = Vec::new();
    let entity = |bits: u64| match crate::command::resolve_entity(world, bits) {
        Some(entity) => format!(
            "entity {bits} \"{}\"",
            crate::outliner::display_name(world, entity)
        ),
        None => format!("entity {bits} (missing)"),
    };
    if let Some(object) = params.as_object() {
        for (key, value) in object {
            let values: Vec<&Value> = match value {
                Value::Array(items) => items.iter().collect(),
                other => vec![other],
            };
            if ENTITY_KEYS.contains(&key.as_str()) {
                touches.extend(values.iter().filter_map(|v| v.as_u64()).map(&entity));
                touches.extend(values.iter().filter_map(|v| match staged_ref(v) {
                    Some(Ok(id)) => Some(format!("the entity staged call {id} creates")),
                    _ => None,
                }));
            } else if PATH_KEYS.contains(&key.as_str()) {
                touches.extend(
                    values
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|path| format!("file {path}")),
                );
            }
        }
    }
    if creates_entity(method.name) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("unnamed");
        touches.insert(0, format!("new entity \"{name}\""));
    }
    let takes_entities = method.params.iter().any(|p| p.name == "entities");
    if touches.is_empty() {
        touches.push(if takes_entities && params.get("entities").is_none() {
            "the current selection".to_string()
        } else {
            "editor state".to_string()
        });
    }
    json!({"summary": summary, "permission": method.permission.name(), "touches": touches})
}

/// Whether a method creates an entity and answers its id as `entity` (what a `staged_ref`
/// can stand for).
fn creates_entity(method: &str) -> bool {
    ["spawn", "duplicate", "paste", "create_entity"]
        .iter()
        .any(|verb| method.contains(verb))
}

/// The staged call id a parameter value stands for when it is `{"staged_ref": <id>}`
/// (KI-ED-112, ADR-10216): the entity the earlier staged call creates.
fn staged_ref(value: &Value) -> Option<Result<u64, ()>> {
    let object = value.as_object()?;
    let target = object.get(STAGED_REF)?;
    if object.len() != 1 {
        return Some(Err(()));
    }
    Some(target.as_u64().ok_or(()))
}

/// Whether `value` fits a schema `kind` (`|`-separated JSON types, or `any`). A `staged_ref`
/// placeholder fits an entity-id slot (`integer`) and is checked separately.
fn fits_kind(value: &Value, kind: &str) -> bool {
    kind.split('|').map(str::trim).any(|k| match k {
        "any" | "" => true,
        "string" => value.is_string(),
        "integer" => value.is_u64() || value.is_i64() || staged_ref(value).is_some(),
        "number" => value.is_number() || staged_ref(value).is_some(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        // A kind this check does not know: leave it to the handler.
        _ => true,
    })
}

/// Collects every `staged_ref` in `value` (also inside arrays and objects).
fn collect_refs(value: &Value, out: &mut Vec<Result<u64, ()>>) {
    if let Some(found) = staged_ref(value) {
        out.push(found);
        return;
    }
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect_refs(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_refs(item, out)),
        _ => {}
    }
}

/// Whether a method's parameter `key` holds entity ids. Ambiguous target/source keys need a
/// schema description naming an entity: a camera's orbit target is numeric data (see ADR-13319).
fn entity_param(method: &MethodSchema, key: &str) -> bool {
    if matches!(key, "target" | "targets" | "source") {
        return method.params.iter().any(|param| {
            param.name == key
                && param
                    .description
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .any(|word| word.eq_ignore_ascii_case("entity") || word.eq_ignore_ascii_case("entities"))
        });
    }
    ENTITY_KEYS.contains(&key)
        || key.ends_with("_entity")
        || key.ends_with("_entities")
        || method
            .params
            .iter()
            .any(|param| param.name == key && param.description.to_ascii_lowercase().contains("entity id"))
}

/// Collects the integers of an entity parameter's value (a number or nested arrays of them).
/// Objects are `staged_ref` placeholders or structured values and are left alone.
fn collect_ids(value: &Value, out: &mut Vec<u64>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect_ids(item, out)),
        other => out.extend(other.as_u64()),
    }
}

/// `(entity id, guid)` for each entity the call's entity parameters name that exists now and
/// has a guid: what a restored call needs to find the same entities in a later run.
fn entity_guids(world: &World, method: &MethodSchema, params: &Value) -> Vec<(u64, u128)> {
    let mut ids = Vec::new();
    if let Some(object) = params.as_object() {
        for (key, value) in object {
            if entity_param(method, key) {
                collect_ids(value, &mut ids);
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .filter_map(|id| {
            let entity = crate::command::resolve_entity(world, id)?;
            let guid = world.get::<regia_scene::prelude::EntityGuid>(entity)?;
            Some((id, guid.0.0))
        })
        .collect()
}

/// A restored call's parameters with each entity id from the run that staged it replaced by the
/// id of the entity holding the same guid now. An id without a saved guid, or whose guid is no
/// longer in the level, fails: a run's entity ids mean nothing in the next run.
fn remap_entities(
    method: &MethodSchema,
    params: &Value,
    guids: &[(u64, u128)],
    live: &std::collections::HashMap<u128, Entity>,
) -> Result<Value, String> {
    fn remap(
        value: &mut Value,
        guids: &[(u64, u128)],
        live: &std::collections::HashMap<u128, Entity>,
    ) -> Result<(), String> {
        match value {
            Value::Array(items) => items.iter_mut().try_for_each(|item| remap(item, guids, live)),
            Value::Number(number) => {
                let Some(id) = number.as_u64() else {
                    return Ok(());
                };
                let guid = guids
                    .iter()
                    .find(|(saved, _)| *saved == id)
                    .map(|(_, guid)| *guid)
                    .ok_or_else(|| {
                        format!("entity {id} had no guid when staged and cannot be found after a restart")
                    })?;
                let entity = live.get(&guid).ok_or_else(|| {
                    format!(
                        "entity {id} (guid {}) is no longer in the level",
                        regia_core::id::Guid(guid)
                    )
                })?;
                *value = json!(entity.to_bits());
                Ok(())
            }
            _ => Ok(()),
        }
    }
    let mut params = params.clone();
    if let Some(object) = params.as_object_mut() {
        for (key, value) in object.iter_mut() {
            if entity_param(method, key) {
                remap(value, guids, live)?;
            }
        }
    }
    Ok(params)
}

/// Checks a call at staging time, so a malformed call is refused to the agent that made it
/// and not found at the owner's approval (KI-ED-112, ADR-10216): the parameters are an object,
/// every required parameter is present, every present one fits its declared type, and every
/// `staged_ref` names an earlier, still-staged call that creates an entity.
fn validate_staged(method: &MethodSchema, params: &Value, earlier: &[Staged]) -> Result<(), String> {
    let empty = serde_json::Map::new();
    let object = match params {
        Value::Object(map) => map,
        Value::Null => &empty,
        _ => return Err("params must be an object".to_string()),
    };
    for param in method.params {
        match object.get(param.name) {
            None | Some(Value::Null) if param.required => {
                return Err(format!("`{}` is required", param.name));
            }
            Some(value) if !value.is_null() && !fits_kind(value, param.kind) => {
                return Err(format!("`{}` must be {}", param.name, param.kind));
            }
            _ => {}
        }
    }
    let mut refs = Vec::new();
    collect_refs(params, &mut refs);
    for found in refs {
        let id = found.map_err(|()| {
            "staged_ref is {\"staged_ref\": <staged_id>} with nothing else in the object".to_string()
        })?;
        match earlier.iter().find(|staged| staged.id == id) {
            None => return Err(format!("staged_ref {id} names no staged call of this session")),
            Some(staged) if !creates_entity(&staged.method) => {
                return Err(format!(
                    "staged_ref {id} names {}, which creates no entity",
                    staged.method
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Replaces each `{"staged_ref": id}` in `value` with the entity id the earlier call answered.
fn substitute_refs(value: &Value, made: &[(u64, u64)]) -> Result<Value, u64> {
    if let Some(Ok(id)) = staged_ref(value) {
        return made
            .iter()
            .find(|(staged, _)| *staged == id)
            .map(|(_, entity)| json!(entity))
            .ok_or(id);
    }
    Ok(match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_refs(item, made))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| Ok((key.clone(), substitute_refs(item, made)?)))
                .collect::<Result<_, u64>>()?,
        ),
        other => other.clone(),
    })
}

/// `staged`: the owner approves (runs) or rejects the session's staged calls, all of them or
/// the `items` named by id. Approved calls run in staging order as one undo entry; if one
/// fails, the calls before it are reverted and nothing stays applied.
fn decide_staged(world: &mut World, id: u64, params: &Value) -> Result<Value, RpcError> {
    let budget_text = session_budget_text(world);
    regia_agent::seat::current(world);
    let approve = params
        .get("approve")
        .and_then(Value::as_bool)
        .ok_or_else(|| error("session_bad_staged", "approve is a boolean"))?;
    let items = staged_item_ids(params)?;
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    let chosen = {
        let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
        let session = sessions
            .sessions
            .get_mut(&id)
            .ok_or_else(|| error("session_not_found", "No such agent session"))?;
        if session.staged.is_empty() {
            return Err(error("session_bad_staged", "No calls are staged"));
        }
        // A kept queue names entities and files of the project it was staged in.
        if approve && project.as_ref() != Some(&session.root) {
            return Err(error(
                "session_staged_other_project",
                "These calls were staged in another project; open it to approve them, or reject them",
            ));
        }
        if let Some(items) = &items
            && (items.is_empty()
                || items
                    .iter()
                    .any(|item| !session.staged.iter().any(|s| s.id == *item)))
        {
            return Err(error(
                "session_bad_staged",
                "items names a call that is not staged",
            ));
        }
        let (chosen, kept): (Vec<Staged>, Vec<Staged>) = std::mem::take(&mut session.staged)
            .into_iter()
            .partition(|staged| items.as_ref().is_none_or(|items| items.contains(&staged.id)));
        session.staged = kept;
        chosen
    };
    let ids: Vec<u64> = chosen.iter().map(|s| s.id).collect();
    let outcome = if approve {
        run_staged(world, &chosen, StagedFinish::Commit)
    } else {
        Ok(())
    };
    // A staged edit that landed changes the scene. The offer is a question, not a play start.
    if approve && outcome.is_ok() {
        crate::playtest_checklist::note_scene_change(world, id);
    }
    let mut sessions = world.resource_mut::<AgentSessions>();
    let Some(session) = sessions.sessions.get_mut(&id) else {
        return Err(error("session_not_found", "No such agent session"));
    };
    if let Err(StagedRun::Busy) = outcome {
        // Nothing ran: the chosen calls go back, still in staging order.
        session.staged.extend(chosen);
        session.staged.sort_by_key(|staged| staged.id);
        return Err(error(
            "session_staged_busy",
            "Another undo transaction is open; approve again after it ends",
        ));
    }
    let count = ids.len();
    let (record, failure) = match (&outcome, approve) {
        (Ok(()), true) => (format!("Approved {count} staged calls"), None),
        (Ok(()), false) => (format!("Rejected {count} staged calls"), None),
        (Err(StagedRun::Busy), _) => (String::new(), None),
        (Err(StagedRun::Failed(index, cause)), _) => {
            let method = chosen.get(*index).map_or("", |s| s.method.as_str());
            (
                format!(
                    "Approved {count} staged calls; {method} failed ({}) and none were applied",
                    cause.message
                ),
                Some(error(
                    "session_staged_failed",
                    &format!(
                        "Staged call {} ({method}) failed: {}. None of the approved calls were applied",
                        ids.get(*index).copied().unwrap_or_default(),
                        cause.message
                    ),
                )),
            )
        }
    };
    session.record("user", &record);
    // The child learns the decision; a stopped child cannot be told.
    if session.process.is_some() {
        let _ = session.send(json!({"kind":"staged_decision", "mode":session.mode,
            "approved": approve && outcome.is_ok(), "items": ids}));
    }
    session.save_staged();
    session.flush_history();
    match failure {
        Some(failure) => Err(failure),
        None => Ok(session.snapshot(&budget_text)),
    }
}

/// Why approved staged calls did not all run.
pub(crate) enum StagedRun {
    /// Another undo transaction is open; nothing ran.
    Busy,
    /// The call at this index failed with this error; the calls before it were reverted.
    Failed(usize, RpcError),
}

/// Whether `run_staged` commits the approval transaction or leaves it open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StagedFinish {
    /// Commit, as an approval does.
    Commit,
    /// Leave the transaction open so the caller can read the world, then abort.
    Hold,
}

/// The `items` array shared by approval and preview. `None` means every staged call.
pub(crate) fn staged_item_ids(params: &Value) -> Result<Option<Vec<u64>>, RpcError> {
    match params.get("items") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_u64()
                    .ok_or_else(|| error("session_bad_staged", "items holds staged call ids"))
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err(error("session_bad_staged", "items holds staged call ids")),
    }
}

/// Clones the staged calls a preview will run, in staging order. The queue is left in place.
pub(crate) fn copy_staged_for_preview(
    world: &World,
    id: u64,
    params: &Value,
) -> Result<Vec<Staged>, RpcError> {
    let items = staged_item_ids(params)?;
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone());
    let sessions = world
        .get_resource::<AgentSessions>()
        .ok_or_else(|| error("session_not_found", "No such agent session"))?;
    let session = sessions
        .sessions
        .get(&id)
        .ok_or_else(|| error("session_not_found", "No such agent session"))?;
    if session.staged.is_empty() {
        return Err(error("session_bad_staged", "No calls are staged"));
    }
    if project.as_ref() != Some(&session.root) {
        return Err(error(
            "session_staged_other_project",
            "These calls were staged in another project; open it to preview them, or reject them",
        ));
    }
    if let Some(items) = &items
        && (items.is_empty()
            || items
                .iter()
                .any(|item| !session.staged.iter().any(|staged| staged.id == *item)))
    {
        return Err(error(
            "session_bad_staged",
            "items names a call that is not staged",
        ));
    }
    Ok(session
        .staged
        .iter()
        .filter(|staged| items.as_ref().is_none_or(|items| items.contains(&staged.id)))
        .cloned()
        .collect())
}

/// Runs approved staged calls in order inside one undo transaction (the owner's, not an agent
/// transaction, so every command they push joins it). On a failure it aborts the transaction,
/// reverting the calls before it, and returns the failing index and its error.
/// `Hold` leaves the transaction open so a preview can read the world and then abort.
pub(crate) fn run_staged(world: &mut World, calls: &[Staged], finish: StagedFinish) -> Result<(), StagedRun> {
    let _span = tracing::trace_span!("agent_sessions_run_staged", calls = calls.len()).entered();
    crate::procgen::undo::drain(world);
    let label = format!("Agent proposal ({} calls)", calls.len());
    let proposal_author = calls.first().map(|call| {
        let name = call
            .scope
            .tool
            .strip_prefix("hosted-agent:")
            .unwrap_or(&call.scope.tool)
            .to_string();
        let turn = crate::agent_turns::current_hosted_turn(world, call.scope.id);
        crate::history_author::HistoryAuthor::agent(Some(name), Some(call.scope.id), turn)
    });
    {
        let mut stack =
            world.get_resource_or_insert_with::<crate::command::UndoStack>(crate::command::UndoStack::new);
        stack.set_active_author(proposal_author);
        if stack.transaction_begin(label).is_err() {
            stack.set_active_author(None);
            return Err(StagedRun::Busy);
        }
    }
    // (staged id, entity id) of each create-style call that ran, for later `staged_ref`s.
    let mut made: Vec<(u64, u64)> = Vec::new();
    // Guid -> entity, built once when a restored call needs it (its ids are from an earlier run).
    let mut live: Option<std::collections::HashMap<u128, Entity>> = None;
    for (index, call) in calls.iter().enumerate() {
        let remapped = if call.restored {
            let live = live.get_or_insert_with(|| {
                world
                    .query::<(Entity, &regia_scene::prelude::EntityGuid)>()
                    .iter(world)
                    .map(|(entity, guid)| (guid.0.0, entity))
                    .collect()
            });
            let schema = world
                .get_resource::<regia_agent::extension::AgentExtension>()
                .and_then(|ext| ext.method_schema(&call.method).cloned());
            match schema {
                Some(schema) => remap_entities(&schema, &call.params, &call.guids, live),
                None => Err(format!("{} is no longer an editor method", call.method)),
            }
        } else {
            Ok(call.params.clone())
        };
        let remapped = match remapped {
            Ok(params) => params,
            Err(reason) => {
                abort_staged(world);
                return Err(StagedRun::Failed(index, error("session_staged_failed", &reason)));
            }
        };
        let params = match substitute_refs(&remapped, &made) {
            Ok(params) => params,
            Err(id) => {
                let cause = error(
                    "session_staged_failed",
                    &format!("staged_ref {id} names a call that was not approved or made no entity"),
                );
                abort_staged(world);
                return Err(StagedRun::Failed(index, cause));
            }
        };
        let (reply, answer) = crossbeam_channel::bounded(1);
        world.insert_resource(crate::agent_turns::ActiveHostedCaller(Arc::clone(&call.scope)));
        world.insert_resource(ApprovedCall);
        regia_agent::process_hosted_request(
            world,
            regia_agent::scope::ScopedInbound {
                request: regia_agent::protocol::Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(call.id)),
                    method: call.method.clone(),
                    params,
                },
                reply,
                scope: Arc::clone(&call.scope),
            },
            Some(&[
                Permission::Read,
                Permission::Play,
                Permission::EditScene,
                Permission::Assets,
            ]),
            // The call was stageable when staged; recheck the name-level rules (the world is
            // borrowed by the dispatcher here). Project permissions still apply as usual.
            |method| {
                if method.name.starts_with("editor.")
                    && method.name != "editor.agent_sessions"
                    && method.name != "agent.panel"
                    && !UNSTAGEABLE.contains(&method.name)
                    && matches!(method.permission, Permission::EditScene | Permission::Assets)
                {
                    Ok(())
                } else {
                    Err(denied(
                        "seat_staging_unsupported",
                        "This call cannot run as an approved proposal",
                    ))
                }
            },
        );
        world.remove_resource::<crate::agent_turns::ActiveHostedCaller>();
        world.remove_resource::<ApprovedCall>();
        let failure = match answer.try_recv() {
            Ok(regia_agent::protocol::Response {
                error: None, result, ..
            }) => {
                if let Some(entity) = result.as_ref().and_then(|r| r["entity"].as_u64()) {
                    made.push((call.id, entity));
                }
                None
            }
            Ok(regia_agent::protocol::Response {
                error: Some(cause), ..
            }) => Some(cause),
            Err(_) => Some(error("session_staged_failed", "The call did not finish")),
        };
        if let Some(cause) = failure {
            abort_staged(world);
            return Err(StagedRun::Failed(index, cause));
        }
    }
    crate::procgen::undo::drain(world);
    if finish == StagedFinish::Commit
        && let Some(mut stack) = world.get_resource_mut::<crate::command::UndoStack>()
    {
        let _ = stack.transaction_commit();
    }
    crate::undo_agent::request_idle(world);
    Ok(())
}

/// Aborts the approval's undo transaction, reverting the calls that ran, and drops the
/// reverted entities from the selection (as `editor.transaction_abort` does).
pub(crate) fn abort_staged(world: &mut World) {
    crate::procgen::undo::drain(world);
    let mut stack = world
        .remove_resource::<crate::command::UndoStack>()
        .unwrap_or_default();
    let _ = stack.transaction_abort(world);
    stack.set_active_author(None);
    world.insert_resource(stack);
    if let Some(mut selection) = world.remove_resource::<crate::selection::Selection>() {
        selection.retain_alive(world);
        world.insert_resource(selection);
    }
}

fn guard(mode: Mode, plan_pending: bool, stage: bool, method: &MethodSchema) -> Result<(), RpcError> {
    if matches!(method.name, "editor.agent_sessions" | "agent.panel")
        || (mode == Mode::Propose && method.permission == Permission::Review)
    {
        return Err(denied(
            "session_owner_only",
            "Hosted agents cannot approve work or control sessions",
        ));
    }
    if method.name == "project.seat_set" {
        return Ok(());
    }
    if method.permission == Permission::Read || (mode != Mode::Ask && method.permission == Permission::Play) {
        return Ok(());
    }
    if mode == Mode::Ask {
        return Err(denied("F0012", "Ask only grants the Read permission class"));
    }
    if plan_pending {
        return Err(denied(
            "session_plan_pending",
            "The owner must approve the current plan first",
        ));
    }
    if mode == Mode::Propose
        && !matches!(
            method.name,
            "review.propose" | "review.reject" | "editor.notifications_post" | "project.seat_set"
        )
    {
        // Past every permission and plan check: the tick stages the call instead of running it.
        if stage {
            return Err(RpcError::new(
                PERMISSION_DENIED,
                STAGE_SIGNAL,
                "staged for the owner's approval",
                "",
            ));
        }
        return Err(denied(
            "seat_staging_unsupported",
            "Propose stages live editor.* edits and file changes through review.propose; this call can be neither",
        ));
    }
    Ok(())
}

/// Dispatches a Propose session's stageable call through the ordinary permission path; when
/// the guard signals staging, queues it with a preview and answers `{staged, staged_id, ...}`.
/// Any other answer (a permission or plan refusal) goes to the caller unchanged.
fn dispatch_or_stage(
    world: &mut World,
    inbound: regia_agent::scope::ScopedInbound,
    plan_pending: bool,
    budget_closed: bool,
) {
    let regia_agent::scope::ScopedInbound {
        request,
        reply,
        scope,
    } = inbound;
    let (inner, answer) = crossbeam_channel::bounded(1);
    regia_agent::process_hosted_request(
        world,
        regia_agent::scope::ScopedInbound {
            request: request.clone(),
            reply: inner,
            scope: Arc::clone(&scope),
        },
        Some(&[
            Permission::Read,
            Permission::Play,
            Permission::EditScene,
            Permission::Assets,
        ]),
        |method| {
            budget_refusal(method, budget_closed)?;
            guard(Mode::Propose, plan_pending, true, method)
        },
    );
    // The guard refuses before any handler runs, so the answer is already here.
    let Ok(response) = answer.try_recv() else {
        return;
    };
    let signalled = response
        .error
        .as_ref()
        .and_then(|e| e.data.as_ref())
        .is_some_and(|data| data["code"] == STAGE_SIGNAL);
    if !signalled {
        let _ = reply.send(response);
        return;
    }
    let result = enqueue(world, request, scope);
    let response = match result {
        Ok(value) => regia_agent::protocol::Response::ok(response.id, value),
        Err(error) => regia_agent::protocol::Response::err(response.id, error),
    };
    let _ = reply.send(response);
}

fn enqueue(
    world: &mut World,
    request: regia_agent::protocol::Request,
    scope: Arc<ToolScope>,
) -> Result<Value, RpcError> {
    let method = world
        .get_resource::<regia_agent::extension::AgentExtension>()
        .and_then(|ext| ext.method_schema(&request.method).cloned())
        .ok_or_else(|| error("seat_staging_unsupported", "No stageable editor method"))?;
    let guids = entity_guids(world, &method, &request.params);
    let preview = preview(world, &method, &request.params);
    let mut sessions = world.resource_mut::<AgentSessions>();
    let session = sessions
        .sessions
        .get_mut(&scope.id)
        .ok_or_else(|| error("session_not_found", "No assistant session"))?;
    validate_staged(&method, &request.params, &session.staged)
        .map_err(|reason| error("session_staged_invalid", &reason))?;
    if session.staged.len() >= MAX_STAGED {
        return Err(denied("session_staged_full", "32 calls are already staged"));
    }
    let staged_id = session.next_staged;
    let preview: Value =
        serde_json::from_str(&session.redact(&preview.to_string())).unwrap_or_else(|_| json!({}));
    let params_text = session.redact(&request.params.to_string());
    let staged = Staged {
        id: staged_id,
        method: request.method,
        params: request.params,
        scope,
        preview,
        params_text,
        guids,
        restored: false,
    };
    if session.staged_bytes(Some(&staged), staged_id + 1).is_err() {
        return Err(denied(
            "session_staged_full",
            "Saved staged calls would exceed 8 MiB; split the call or wait for the owner to decide the queue",
        ));
    }
    session.notification = true;
    session.next_staged += 1;
    session.record(
        "system",
        &format!(
            "Staged {}: {}",
            staged.method,
            staged.preview["touches"]
                .as_array()
                .map(|t| t.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        ),
    );
    let answer = json!({"staged": true, "staged_id": staged_id, "session": session.id,
        "preview": staged.preview, "pending": session.staged.len() + 1});
    session.staged.push(staged);
    session.save_staged();
    session.flush_history();
    Ok(answer)
}

#[derive(Resource)]
struct ApprovedCall;

/// Cancels staged work and connection allowances when the project ceiling is lowered or another
/// project opens. A hosted session keeps its staged queue across a project change: the queue is
/// saved with the project it was staged in, and approval is refused while another one is open.
/// An outside connection's queue never crosses projects. The hook runs before the cached
/// [`regia_agent::seat::ProjectSeat`] is replaced, so that resource still names the old project.
pub(crate) fn seat_lowered(world: &mut World) {
    let root = crate::agent_ext::agent_root(world);
    let switched = world
        .get_resource::<regia_agent::seat::ProjectSeat>()
        .is_some_and(|old| old.root != root);
    let off =
        switched && regia_agent::seat::read(&root).map_or(true, |seat| seat == regia_agent::seat::Seat::Off);
    if let Some(mut sessions) = world.get_resource_mut::<AgentSessions>() {
        for session in sessions.sessions.values_mut() {
            let keep = switched && session.external.is_none() && !(off && session.root == root);
            if !keep {
                session.staged.clear();
                session.save_staged();
            }
            session.plan = None;
            session.allowed_while_off = false;
            session.attention = false;
        }
        if let Some(server) = &sessions.server {
            for _ in 0..server.inbox.len() {
                if let Ok(inbound) = server.inbox.try_recv() {
                    regia_agent::seat::cancel_queued(regia_agent::server::Inbound {
                        request: inbound.request,
                        reply: inbound.reply,
                    });
                }
            }
        }
        if let Some(held) = sessions.held.take() {
            regia_agent::seat::cancel_queued(regia_agent::server::Inbound {
                request: held.request,
                reply: held.reply,
            });
        }
    }
}

/// Applies the seat ceiling and reuses the session queue for outside and hosted assistants.
pub(crate) fn seat_dispatch(
    world: &mut World,
    request: &regia_agent::protocol::Request,
    method: &MethodSchema,
) -> Option<Result<Value, RpcError>> {
    let context = world
        .get_resource::<regia_agent::seat::AssistantContext>()
        .copied()?;
    let seat = regia_agent::seat::current(world);
    let connection = world
        .get_resource::<regia_agent::server::ConnectionLease>()
        .filter(|c| c.is_assistant() && c.id() == context.id)
        .cloned();
    if let Some(connection) = &connection {
        let root = crate::agent_ext::agent_root(world);
        let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
        if !sessions.sessions.contains_key(&context.id) {
            // A stopped session with calls waiting for the maker goes only when the list is full.
            sessions
                .sessions
                .retain(|_, s| s.is_live() || !s.staged.is_empty());
            if sessions.sessions.len() >= MAX_SESSIONS {
                sessions.sessions.retain(|_, s| s.is_live());
            }
            if sessions.sessions.len() >= MAX_SESSIONS {
                return Some(Err(error(
                    "session_limit",
                    "Stop an agent before connecting another",
                )));
            }
            sessions.sessions.insert(
                context.id,
                Session {
                    id: context.id,
                    name: "Outside assistant".into(),
                    mode: if seat == regia_agent::seat::Seat::Drive {
                        Mode::Act
                    } else {
                        Mode::Propose
                    },
                    token: String::new(),
                    process: None,
                    external: Some(connection.clone()),
                    follows_seat: true,
                    allowed_while_off: false,
                    off_notified: false,
                    messages: VecDeque::new(),
                    plan: None,
                    history: PathBuf::new(),
                    root,
                    history_error: false,
                    history_dirty: false,
                    secrets: Vec::new(),
                    output_backlog: false,
                    staged: Vec::new(),
                    next_staged: 1,
                    attention: false,
                    notification: false,
                    restored: false,
                    usage: crate::agent_usage::SessionUsage::default(),
                },
            );
        }
    }
    let root = crate::agent_ext::agent_root(world);
    let state = world
        .get_resource::<AgentSessions>()
        .and_then(|s| s.sessions.get(&context.id))
        .map(|s| {
            (
                s.effective_mode(seat),
                s.allowed_while_off,
                s.off_notified,
                s.plan.as_ref().is_some_and(|p| !p.approved),
                s.root == root,
            )
        });
    let Some((mode, allowed, notified, pending, active)) = state else {
        if let Err(error) = regia_agent::seat::check(world, method) {
            return Some(Err(error));
        }
        if method.permission == Permission::Review
            || matches!(
                method.name,
                "editor.agent_sessions" | "agent.panel" | "editor.seat_client"
            )
        {
            return Some(Err(denied(
                "session_owner_only",
                "The maker controls sessions and approvals",
            )));
        }
        if seat == regia_agent::seat::Seat::Assist
            && method.mutating
            && method.permission != Permission::Play
            && !matches!(
                method.name,
                "project.seat_set" | "review.propose" | "review.reject" | "editor.notifications_post"
            )
        {
            return Some(Err(denied(
                "seat_staging_unsupported",
                "No proposal session is available",
            )));
        }
        return None;
    };
    if !active {
        return Some(Err(error("session_stopped", "The project changed")));
    }
    if seat == regia_agent::seat::Seat::Off && !allowed {
        if connection.is_some() && !notified {
            if let Some(session) = world
                .resource_mut::<AgentSessions>()
                .sessions
                .get_mut(&context.id)
            {
                session.off_notified = true;
            }
            let mut notifications =
                world.get_resource_or_insert_with::<crate::notifications::Notifications>(Default::default);
            let note = notifications.post_separate(
                crate::notifications::NotificationLevel::Info,
                "agent-seat",
                "An agent client connected; your project's agent seat is off",
            );
            notifications.add_action(note, &format!("disconnect:{}", context.id), "Disconnect");
            notifications.add_action(note, &format!("allow:{}", context.id), "Allow for this session");
        }
        if matches!(method.name, "agent.hello" | "project.seat") {
            return None;
        }
        return Some(Err(regia_agent::seat::error(
            "seat_off",
            "The project's assistant seat is off",
        )));
    }
    if method.permission == Permission::Review
        || matches!(
            method.name,
            "editor.agent_sessions" | "agent.panel" | "editor.seat_client"
        )
    {
        return Some(Err(denied(
            "session_owner_only",
            "Assistant approval and session controls belong to the maker",
        )));
    }
    if method.name == "project.seat_set" {
        return None;
    }
    let propose = seat != regia_agent::seat::Seat::Drive || mode == Mode::Propose;
    if propose
        && !matches!(
            method.permission,
            Permission::Read | Permission::Play | Permission::EditScene | Permission::Assets
        )
    {
        return Some(Err(regia_agent::seat::error(
            "seat_permission_denied",
            "The assist seat does not grant this permission",
        )));
    }
    if world.contains_resource::<ApprovedCall>() {
        return None;
    }
    if mode == Mode::Ask && method.permission != Permission::Read {
        return Some(Err(denied("F0012", "Ask grants read permission")));
    }
    if method.permission == Permission::Read || method.permission == Permission::Play {
        return None;
    }
    if pending {
        return Some(Err(denied(
            "session_plan_pending",
            "Approve the plan before editing",
        )));
    }
    if !propose
        || matches!(
            method.name,
            "review.propose" | "review.reject" | "editor.notifications_post" | "project.seat_set"
        )
    {
        return None;
    }
    if !stageable(world, method.name) {
        return Some(Err(denied(
            "seat_staging_unsupported",
            "This method cannot run as a proposal",
        )));
    }
    let mut scope = ToolScope::new(
        "Outside assistant",
        [
            Permission::Read,
            Permission::Play,
            Permission::EditScene,
            Permission::Assets,
        ],
        vec!["*".into()],
    );
    scope.id = context.id;
    Some(enqueue(world, request.clone(), Arc::new(scope)))
}

/// Proposals shown in Agent Changes, including implicit outside sessions.
pub fn seat_proposals(world: &World) -> Vec<Value> {
    world
        .get_resource::<AgentSessions>()
        .map(|sessions| {
            sessions
                .sessions
                .values()
                .flat_map(|session| {
                    session.staged.iter().map(|staged| {
                        let mut value = staged.snapshot();
                        value["session"] = json!(session.id);
                        value
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Handles the maker's connection decision without changing the persisted seat.
pub fn seat_client(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if world.contains_resource::<regia_agent::seat::AssistantContext>() {
        return Err(denied(
            "session_owner_only",
            "The maker controls connected clients",
        ));
    }
    let id = params
        .get("session")
        .and_then(Value::as_u64)
        .ok_or_else(|| error("session_not_found", "session is required"))?;
    let budget_text = session_budget_text(world);
    let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
    let session = sessions
        .sessions
        .get_mut(&id)
        .ok_or_else(|| error("session_not_found", "No such session"))?;
    match params.get("action").and_then(Value::as_str) {
        Some("allow") => {
            session.allowed_while_off = true;
            session.mode = Mode::Propose;
        }
        Some("disconnect") => session.stop(),
        _ => return Err(error("session_bad_action", "action is allow or disconnect")),
    }
    Ok(session.snapshot(&budget_text))
}

/// Consumes connection-notification button clicks from the maker's UI.
pub(crate) fn seat_notifications(world: &mut World) {
    let actions = world
        .get_resource_mut::<crate::notifications::Notifications>()
        .map(|mut n| n.take_triggered("agent-seat"))
        .unwrap_or_default();
    for action in actions {
        if let Some((action, session)) = action.action.split_once(':')
            && let Ok(session) = session.parse::<u64>()
        {
            let _ = seat_client(world, &json!({"action":action,"session":session}));
        }
    }
}

/// Whether the root a running session works in (`works_in`) is gone. A started agent works in the
/// open `project` and ends with it. An outside assistant works in the root its paths resolve
/// against (`agent_root`), which exists without an open project: the editor answers it on the
/// screen for a project another editor holds, and only a change of that root ends its session.
fn root_is_gone(works_in: &Path, outside: bool, project: Option<&Path>, agent_root: Option<&Path>) -> bool {
    let current = if outside { agent_root } else { project };
    current != Some(works_in)
}

/// Marks one editor frame on every agent clock in `world` until the guards drop. The editor draws and
/// presents outside `App::update`, so a caller that passed a longer `timeout_ms` waits for a slow draw
/// here instead of getting `no_frame` (ADR-16903).
#[must_use]
pub fn mark_editor_frame(world: &World) -> Vec<regia_agent::frame_watch::HostFrame> {
    let board = world
        .get_resource::<regia_agent::RenderOutBoard>()
        .map(|board| board.frames().host_frame());
    let sessions = world
        .get_resource::<AgentSessions>()
        .map(|sessions| sessions.tokens.frames().host_frame());
    let scoped = world
        .get_resource::<regia_agent::scope::ScopedInbox>()
        .map(|scoped| scoped.tokens.frames().host_frame());
    [board, sessions, scoped].into_iter().flatten().collect()
}

/// Drains bounded child output and private protocol requests, including when the panel is closed.
/// An idle tick does not repaint. A child that has accepted `brief` re-reads `brief.md` at most
/// once every two seconds.
pub fn tick(world: &mut World) {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    // Once per opened project (method schemas must be registered to check the saved calls).
    if let Some(root) = &root
        && world
            .get_resource::<AgentSessions>()
            .is_none_or(|sessions| sessions.restored.as_ref() != Some(root))
        && world.contains_resource::<regia_agent::extension::AgentExtension>()
    {
        restore_saved(world, root);
    }
    seat_notifications(world);
    if !world.contains_resource::<AgentSessions>() {
        return;
    }
    let _span = tracing::trace_span!("agent_sessions_tick").entered();
    let seat = regia_agent::seat::current(world);
    let agent_root = world
        .resource::<AgentSessions>()
        .sessions
        .values()
        .any(|s| s.external.is_some())
        .then(|| crate::agent_ext::agent_root(world));
    let mut wake_next_frame = false;
    let budget_text = session_budget_text(world);
    let usage_day = crate::agent_usage::today_ordinal();
    let mut brief_notes = Vec::new();
    let mut running_roots = Vec::new();
    let mut live_ids = Vec::new();
    let mut accepted: Vec<(u64, Vec<String>)> = Vec::new();
    // Read stdout before calls, so an emitted Plan closes the mutation gate before dispatch. A
    // drain that stops at its bound marks the session, and its calls wait for the rest (below).
    let mut accepted_updates: Vec<(u64, Vec<String>)> = Vec::new();
    let mut turn_closes: Vec<(u64, bool)> = Vec::new();
    {
        let mut sessions = world.resource_mut::<AgentSessions>();
        let tokens = sessions.tokens.clone();
        for session in sessions.sessions.values_mut() {
            let mode = session.effective_mode(seat);
            if mode != session.mode {
                session.mode = mode;
                if session.process.is_some() {
                    let _ = session.send(json!({"kind":"mode", "mode":mode}));
                }
            }
            if session.external.as_ref().is_some_and(|c| !c.is_open()) {
                session.end();
            }
            let outside = session.external.is_some();
            if (session.process.is_some() || outside)
                && root_is_gone(&session.root, outside, root.as_deref(), agent_root.as_deref())
            {
                tokens.revoke(session.id);
                session.record("system", "Agent stopped: project changed");
                session.stop();
                turn_closes.push((session.id, true));
                wake_next_frame = true;
                continue;
            }
            if session
                .process
                .as_ref()
                .is_some_and(|p| p.failed.load(Ordering::Acquire))
            {
                tokens.revoke(session.id);
                session.history_error = true;
                session.record("system", "Agent stopped: output queue overflow");
                session.stop();
                turn_closes.push((session.id, true));
                wake_next_frame = true;
                continue;
            }
            let mut drained = 0;
            for _ in 0..8 {
                let event = session
                    .process
                    .as_ref()
                    .and_then(|p| p.events.lock().ok()?.try_recv().ok());
                drained += usize::from(event.is_some());
                match event {
                    Some(ChildEvent::Output(Output::Accepts { kinds }))
                        if crate::agent_turns::validate_accepted_kinds(&kinds) =>
                    {
                        accepted_updates.push((session.id, kinds));
                    }
                    Some(ChildEvent::Output(Output::TurnEnd)) => {
                        turn_closes.push((session.id, false));
                        wake_next_frame = true;
                    }
                    Some(ChildEvent::Output(Output::Question { text })) if text.len() <= MAX_TEXT => {
                        brief_notes.push(crate::project_brief::Note::Spoke { id: session.id });
                        if text.trim().is_empty() {
                            continue;
                        }
                        session.record("agent", &text);
                        turn_closes.push((session.id, false));
                        wake_next_frame = true;
                        session.attention = true;
                        session.notification = true;
                    }
                    Some(ChildEvent::Output(Output::Message { text })) if text.len() <= MAX_TEXT => {
                        brief_notes.push(crate::project_brief::Note::Spoke { id: session.id });
                        session.record("agent", &text)
                    }
                    Some(ChildEvent::Output(Output::Plan { steps }))
                        if !steps.is_empty()
                            && steps.len() <= MAX_STEPS
                            && steps.iter().all(|s| !s.trim().is_empty() && s.len() <= 512) =>
                    {
                        brief_notes.push(crate::project_brief::Note::Spoke { id: session.id });
                        let steps: Vec<String> = steps.iter().map(|s| session.redact(s)).collect();
                        session.record("plan", &steps.join("\n"));
                        turn_closes.push((session.id, false));
                        let revision = session
                            .plan
                            .as_ref()
                            .map_or(1, |plan| plan.revision.saturating_add(1));
                        session.plan = Some(Plan {
                            steps,
                            approved: false,
                            revision,
                        });
                        if session
                            .send(json!({"kind":"plan_pending", "mode":session.mode}))
                            .is_err()
                        {
                            tokens.revoke(session.id);
                            session.stop();
                            turn_closes.push((session.id, true));
                            wake_next_frame = true;
                        }
                    }
                    Some(ChildEvent::Accepts(kinds)) => {
                        crate::agent_diag_push::set_accepts(session.id, kinds.clone());
                        accepted.push((session.id, kinds.clone()));
                        if crate::agent_turns::validate_accepted_kinds(&kinds) {
                            accepted_updates.push((session.id, kinds.clone()));
                        }
                        brief_notes.push(crate::project_brief::Note::Accepts {
                            id: session.id,
                            kinds,
                        });
                    }
                    Some(ChildEvent::Usage(report)) => {
                        let line = crate::agent_usage::SessionUsage::report_line(&report);
                        let was_closed = session.usage.mutation_blocked(&budget_text);
                        if session.usage.record_on(report, usage_day).is_err() {
                            tokens.revoke(session.id);
                            session.record("system", "Agent stopped: session_bad_usage");
                            session.stop();
                            wake_next_frame = true;
                            break;
                        }
                        session.record("system", &line);
                        if !was_closed && session.usage.mutation_blocked(&budget_text) {
                            session.attention = true;
                            session.notification = true;
                            session.record(
                                "system",
                                "session_budget_reached: reported cost reached the session budget. Continue or Stop in the Agent panel. Spending outside the protocol is not stopped.",
                            );
                        }
                        wake_next_frame = true;
                    }
                    Some(ChildEvent::BadUsage) => {
                        tokens.revoke(session.id);
                        session.record("system", "Agent stopped: session_bad_usage");
                        session.stop();
                        wake_next_frame = true;
                        break;
                    }
                    Some(ChildEvent::End | ChildEvent::Fault) => {
                        tokens.revoke(session.id);
                        session.record("system", "Agent ended");
                        session.stop();
                        turn_closes.push((session.id, true));
                        wake_next_frame = true;
                        break;
                    }
                    Some(_) => {
                        tokens.revoke(session.id);
                        session.record("system", "Agent stopped: invalid message or plan limits");
                        session.stop();
                        turn_closes.push((session.id, true));
                        wake_next_frame = true;
                        break;
                    }
                    None => break,
                }
            }
            // A full drain may have left a plan unread; hold this session's calls until it is read.
            session.output_backlog = drained == 8 && session.process.is_some();
            wake_next_frame |= session.output_backlog;
            session.flush_history();
        }
        for (id, session) in &sessions.sessions {
            live_ids.push(*id);
            if session.process.is_some() {
                running_roots.push((*id, session.root.clone()));
            }
        }
    }
    let outbound = crate::project_brief::take_outbound(world, &brief_notes, &running_roots, &live_ids);
    if !outbound.is_empty() {
        let mut sessions = world.resource_mut::<AgentSessions>();
        let mut failed = Vec::new();
        for item in outbound {
            let id = item.session_id();
            let Some(session) = sessions.sessions.get_mut(&id) else {
                continue;
            };
            let ok = match item {
                crate::project_brief::Outbound::Line { value, .. } => session.send(value).is_ok(),
                crate::project_brief::Outbound::Title { text, .. } => {
                    let mode = session.mode;
                    let sent = session
                        .send(json!({"kind":"message","text":&text,"mode":mode}))
                        .is_ok();
                    if sent {
                        session.record("user", &text);
                    }
                    sent
                }
            };
            if !ok {
                failed.push(id);
            }
        }
        for id in failed {
            sessions.tokens.revoke(id);
            if let Some(session) = sessions.sessions.get_mut(&id) {
                session.stop();
            }
        }
    }
    if let Some(line) = crate::agent_diag_push::due_line(world) {
        let sessions = world.resource_mut::<AgentSessions>();
        for session in sessions.sessions.values() {
            if crate::agent_diag_push::accepts_diagnostics(session.id) {
                let _ = session.send(line.clone());
            }
        }
    }
    for (id, kinds) in accepted {
        crate::playtest_checklist::note_accepts(world, id, &kinds);
    }
    for (sid, kinds) in accepted_updates {
        crate::agent_turns::set_accepted_kinds(world, sid, kinds);
    }
    for (sid, interrupted) in turn_closes {
        crate::agent_turns::close_hosted_turn(world, sid, interrupted);
    }
    let mut dispatched = 0;
    let mut holding = false;
    // Marked before anything leaves the inbox (ADR-16903).
    let _draining = world.resource::<AgentSessions>().tokens.frames().host_drain();
    for _ in 0..32 {
        let held = world.resource_mut::<AgentSessions>().held.take();
        // While the presenter is on, a call waits until its step has been shown (ADR-16767).
        let request = held.or_else(|| {
            regia_agent::next_hosted_request(world, |world| {
                let sessions = world.resource::<AgentSessions>();
                sessions.server.as_ref().and_then(|s| s.inbox.try_recv().ok())
            })
        });
        let Some(inbound) = request else {
            break;
        };
        let state = {
            let sessions = world.resource::<AgentSessions>();
            sessions
                .sessions
                .get(&inbound.scope.id)
                .filter(|_| sessions.tokens.is_live(inbound.scope.id))
                .map(|s| {
                    (
                        s.mode,
                        s.plan.as_ref().is_some_and(|p| !p.approved),
                        s.output_backlog,
                        s.usage.mutation_blocked(&budget_text),
                    )
                })
        };
        // Unread stdout may hold a plan emitted before this call: wait for the next drain. Later
        // requests stay in the inbox behind it, so the order is kept.
        if state.is_some_and(|(_, _, backlog, _)| backlog) {
            world.resource_mut::<AgentSessions>().held = Some(inbound);
            holding = true;
            break;
        }
        dispatched += 1;
        if let Some((Mode::Propose, plan_pending, _, budget_closed)) = state
            && stageable(world, &inbound.request.method)
        {
            dispatch_or_stage(world, inbound, plan_pending, budget_closed);
            // Staging happens after UI drawing; request one more frame for attention.
            wake_next_frame = true;
        } else if let Some((mode, plan_pending, _, budget_closed)) = state {
            let session_id = inbound.scope.id;
            let depth_before = world
                .get_resource::<crate::command::UndoStack>()
                .map(|stack| stack.undo_depth())
                .unwrap_or(0);
            let permissions: Option<&[Permission]> = match mode {
                Mode::Ask => Some(&[Permission::Read]),
                Mode::Propose => Some(&[
                    Permission::Read,
                    Permission::Play,
                    Permission::EditScene,
                    Permission::Assets,
                ]),
                Mode::Act => None,
            };
            let hosted_scope = Arc::clone(&inbound.scope);
            world.insert_resource(crate::agent_turns::ActiveHostedCaller(hosted_scope));
            regia_agent::process_hosted_request(world, inbound, permissions, |method| {
                budget_refusal(method, budget_closed)?;
                guard(mode, plan_pending, false, method)
            });
            // Undo depth moves when a live call edits the scene. The offer is a question, not a play start.
            let depth_after = world
                .get_resource::<crate::command::UndoStack>()
                .map(|stack| stack.undo_depth())
                .unwrap_or(0);
            if depth_after != depth_before {
                crate::playtest_checklist::note_scene_change(world, session_id);
            }
            world.remove_resource::<crate::agent_turns::ActiveHostedCaller>();
            crate::undo_agent::request_idle(world);
        } else {
            let id = inbound.request.id.unwrap_or(Value::Null);
            let _ = inbound.reply.send(regia_agent::protocol::Response::err(
                id,
                regia_agent::scope::revoked_error(&inbound.scope.tool),
            ));
        }
    }
    crate::playtest_checklist::observe_code(world);
    let outbound = crate::playtest_checklist::take_outbound(world);
    if !outbound.is_empty() {
        let mut sessions = world.resource_mut::<AgentSessions>();
        let tokens = sessions.tokens.clone();
        for (id, line) in outbound {
            let Some(session) = sessions.sessions.get_mut(&id) else {
                continue;
            };
            if session.process.is_none() {
                continue;
            }
            if session.send(line).is_err() {
                tokens.revoke(id);
                session.record("system", "Agent stopped: playtest line could not be sent");
                session.stop();
                wake_next_frame = true;
            }
        }
    }
    // Event-loop wakes can coalesce. Exhausting either bounded drain must arrange
    // another frame, even if no new child output or request arrives afterward.
    if (wake_next_frame || holding || dispatched == 32)
        && let Some(wake) = &world.resource::<AgentSessions>().wake
    {
        wake();
    }
}

/// Reads a regular file (not a symlink) of at most [`MAX_SAVED_BYTES`].
fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SAVED_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_SAVED_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// The newest [`MAX_MESSAGES`] transcript rows of a session's `.jsonl` history; unreadable rows
/// and unknown roles are skipped.
fn load_history(path: &Path) -> VecDeque<Message> {
    let mut messages = VecDeque::new();
    let Some(bytes) = read_bounded(path) else {
        return messages;
    };
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if row["format_version"] != 1 {
            continue;
        }
        let message = &row["message"];
        let role = match message["role"].as_str() {
            Some("system") => "system",
            Some("user") => "user",
            Some("agent") => "agent",
            Some("plan") => "plan",
            _ => continue,
        };
        let Some(text) = message["text"].as_str() else {
            continue;
        };
        messages.push_back(Message {
            mode: serde_json::from_value(message["mode"].clone()).unwrap_or_default(),
            role,
            text: text.to_string(),
            turn: message["turn"].as_u64(),
        });
        if messages.len() > MAX_MESSAGES {
            messages.pop_front();
        }
    }
    messages
}

/// Checks one saved call against the editor as it is now: still pending, in id order, a method
/// that can still be staged, parameters that still fit its schema, and well-formed guids.
fn restored_call(
    world: &World,
    earlier: &[Staged],
    call: &SavedCall,
    next_staged: u64,
) -> Result<Vec<(u64, u128)>, String> {
    if call.state != "pending" {
        return Err("it is not pending".into());
    }
    if !stageable(world, &call.method) {
        return Err("it can no longer be staged".into());
    }
    if call.id >= next_staged || earlier.last().is_some_and(|last| last.id >= call.id) {
        return Err("its id is out of order".into());
    }
    let schema = world
        .get_resource::<regia_agent::extension::AgentExtension>()
        .and_then(|ext| ext.method_schema(&call.method).cloned())
        .ok_or_else(|| "it is no longer an editor method".to_string())?;
    validate_staged(&schema, &call.params, earlier)?;
    call.entities
        .iter()
        .map(|entity| {
            entity
                .guid
                .parse::<regia_core::id::Guid>()
                .map(|guid| (entity.id, guid.0))
                .map_err(|_| "a saved guid is malformed".to_string())
        })
        .collect()
}

/// A stopped session rebuilt from a saved queue, with a fresh session id (ids restart with the
/// editor) and its transcript from the history file. `None` when the file is not a queue.
fn restore_session(
    world: &World,
    tokens: &ToolTokens,
    root: &Path,
    history: PathBuf,
    queue: SavedQueue,
) -> Option<Session> {
    if queue.format_version != 1
        || queue.agent.trim().is_empty()
        || queue.agent.len() > 128
        || queue.agent.chars().any(char::is_control)
        || queue.calls.is_empty()
        || queue.calls.len() > MAX_STAGED
    {
        return None;
    }
    // The scope gives approved calls the agent's identity and provenance; its token is revoked
    // at once, so nothing can connect with it.
    let (_, scope) = tokens.issue(ToolScope::new(
        format!("hosted-agent:{}", queue.agent),
        [
            Permission::Read,
            Permission::EditScene,
            Permission::Assets,
            Permission::Play,
        ],
        vec!["*".into()],
    ));
    tokens.revoke(scope.id);
    let loaded_usage = read_bounded(&history)
        .map(|bytes| crate::agent_usage::SessionUsage::from_history(&bytes))
        .unwrap_or_else(|| (crate::agent_usage::SessionUsage::default(), false));
    let mut session = Session {
        id: scope.id,
        name: queue.agent,
        mode: queue.mode,
        token: String::new(),
        process: None,
        external: None,
        follows_seat: false,
        allowed_while_off: false,
        off_notified: false,
        messages: load_history(&history),
        plan: None,
        history,
        root: root.to_path_buf(),
        history_error: loaded_usage.1,
        history_dirty: false,
        secrets: env_secrets(),
        output_backlog: false,
        staged: Vec::new(),
        next_staged: queue.next_staged,
        attention: true,
        notification: true,
        restored: true,
        usage: loaded_usage.0,
    };
    for call in queue.calls {
        match restored_call(world, &session.staged, &call, queue.next_staged) {
            Ok(guids) => {
                let preview = if call.preview.is_object() {
                    serde_json::from_str(&session.redact(&call.preview.to_string()))
                        .unwrap_or_else(|_| json!({}))
                } else {
                    json!({"summary":"", "touches":["editor state"]})
                };
                let params_text = session.redact(&call.params.to_string());
                session.staged.push(Staged {
                    id: call.id,
                    method: call.method,
                    params: call.params,
                    scope: Arc::clone(&scope),
                    preview,
                    params_text,
                    guids,
                    restored: true,
                });
            }
            Err(reason) => {
                let method = if call.method.len() <= 128 {
                    call.method.as_str()
                } else {
                    "an unknown method"
                };
                session.record(
                    "system",
                    &format!("Dropped staged call {} ({method}): {reason}", call.id),
                );
            }
        }
    }
    let count = session.staged.len();
    session.record(
        "system",
        &format!("Restored {count} staged calls for review after a restart"),
    );
    Some(session)
}

/// Restores the saved staged queues under `root` as stopped sessions for review, approval or
/// rejection. Runs once per opened project; files are bounded and checked, and a bad file or call
/// is skipped (a dropped call is named in the transcript).
fn restore_saved(world: &mut World, root: &Path) {
    let _span = tracing::trace_span!("agent_sessions_restore").entered();
    let mut found = Vec::new();
    if let Ok(dir) = regia_core::project_path::resolve_write(root, ".regia/agent_sessions")
        && let Ok(entries) = std::fs::read_dir(&dir)
    {
        // Bounded: one history and at most one queue file per session ever started here.
        for entry in entries.flatten().take(4096) {
            let name = entry.file_name();
            if let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(STAGED_SUFFIX)) {
                found.push((stem.to_string(), entry.path()));
            }
        }
    }
    found.sort();
    let tokens = world
        .get_resource_or_insert_with::<AgentSessions>(Default::default)
        .tokens
        .clone();
    let mut restored: Vec<Session> = Vec::new();
    for (stem, path) in found {
        let sessions = world.resource::<AgentSessions>();
        if sessions.sessions.len() + restored.len() >= MAX_SESSIONS {
            break;
        }
        let history = path.with_file_name(format!("{stem}.jsonl"));
        // A session of this run that is still listed keeps its own queue.
        if sessions
            .sessions
            .values()
            .any(|session| session.history == history)
        {
            continue;
        }
        let Some(queue) =
            read_bounded(&path).and_then(|bytes| serde_json::from_slice::<SavedQueue>(&bytes).ok())
        else {
            continue;
        };
        if let Some(session) = restore_session(world, &tokens, root, history, queue) {
            restored.push(session);
        }
    }
    let mut sessions = world.resource_mut::<AgentSessions>();
    sessions.restored = Some(root.to_path_buf());
    for mut session in restored {
        // Calls dropped while restoring leave the file too.
        session.save_staged();
        sessions.sessions.insert(session.id, session);
    }
}

/// Schema and handler for the panel's complete session operation surface.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    let mut methods = vec![(
        MethodSchema {
            name: "editor.agent_sessions",
            tool: "editor_agent_sessions",
            description: "List, start, stop, message or change a configured hosted agent session; approve plans through send; approve or reject a Propose session's staged editor calls through staged. Preview staged calls through staged_preview without saving the result. continue_budget reopens edits after agents.session_budget is reached. Usage totals are display only.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "list (default), start, stop, send, mode, staged, staged_preview, acknowledge, continue_budget, undo_turn, or retry_turn.",
                },
                ParamSchema {
                    name: "command",
                    kind: "string",
                    required: false,
                    description: "Configured command name for start.",
                },
                ParamSchema {
                    name: "session",
                    kind: "integer",
                    required: false,
                    description: "Session id for stop, send, mode, staged, staged_preview, acknowledge, continue_budget, undo_turn, or retry_turn.",
                },
                ParamSchema {
                    name: "mode",
                    kind: "string",
                    required: false,
                    description: "ask (default), propose or act.",
                },
                ParamSchema {
                    name: "text",
                    kind: "string",
                    required: false,
                    description: "Message for send (or override prompt for retry_turn), at most 8192 bytes.",
                },
                ParamSchema {
                    name: "approve_plan",
                    kind: "boolean",
                    required: false,
                    description: "For send: approve or reject the waiting plan instead of sending text.",
                },
                ParamSchema {
                    name: "approve",
                    kind: "boolean",
                    required: false,
                    description: "For staged: true runs the chosen staged calls in order as one undo entry; false discards them.",
                },
                ParamSchema {
                    name: "items",
                    kind: "array",
                    required: false,
                    description: "For staged and staged_preview: staged call ids (default: all of them).",
                },
                ParamSchema {
                    name: "screenshots",
                    kind: "boolean",
                    required: false,
                    description: "For staged_preview: true requires before and after viewport shots. Omit it and a shot is taken only when a viewport is already open.",
                },
                ParamSchema {
                    name: "turn",
                    kind: "integer",
                    required: false,
                    description: "For undo_turn or retry_turn: turn id (default: the session's latest turn).",
                },
                ParamSchema {
                    name: "force",
                    kind: "boolean",
                    required: false,
                    description: "For undo_turn or retry_turn: also undo later edits by you or another session.",
                },
            ],
            result: "{commands,sessions} for list; session snapshot otherwise, with attention: bool, restored: bool, current_turn, turns, accepted_kinds and staged: [{id, method, params, preview, restored}]. staged_preview returns ok, failed_at, error, diff {added, removed, changed, truncated}, screenshots {before, after} and elapsed_ms, and does not apply the calls. usage is {input_tokens, output_tokens, cost:[{amount, currency}]}. budget_closed is bool. usage_reported, usage_summary and usage_days describe the same totals. Staged calls are kept when the session stops and restored when the project reopens. Tokens and command arguments are never returned.",
            mutating: true,
            permission: Permission::Tools,
        },
        agent_sessions as crate::viewport_agent::Handler,
    )];
    // Written as a struct literal so the source scan of `MethodSchema { name: .. }` literals
    // (`cargo xtask book-check`) sees the alias as a registered extension method.
    let alias = MethodSchema {
        name: "agent.panel",
        tool: "agent_panel",
        ..methods[0].0.clone()
    };
    methods.push((alias, agent_sessions));
    methods
}

/// Number of hosted sessions with a question, finished run, or staged calls.
#[must_use]
pub fn attention_count(world: &World) -> usize {
    let sessions = world.get_resource::<AgentSessions>().map_or(0, |sessions| {
        sessions
            .sessions
            .values()
            .filter(|s| s.attention || !s.staged.is_empty())
            .count()
    });
    sessions + crate::playtest_checklist::attention(world)
}

/// Consume one bounded, redacted editor notification; idle frames do no work beyond 16 flags.
pub fn take_notification(world: &mut World) -> Option<String> {
    if regia_agent::seat::current(world) == regia_agent::seat::Seat::Off {
        return None;
    }
    let mut sessions = world.get_resource_mut::<AgentSessions>()?;
    let session = sessions.sessions.values_mut().find(|s| s.notification)?;
    session.notification = false;
    let text = tr!(
        "ed-agent-sessions-attention",
        "Agent { $name } needs attention (session { $id })",
        name = session.name,
        id = session.id
    );
    Some(session.redact(&text))
}

/// Whether a hosted session with `id` currently exists.
pub(crate) fn session_exists(world: &World, id: u64) -> bool {
    world
        .get_resource::<AgentSessions>()
        .is_some_and(|s| s.sessions.contains_key(&id))
}

/// Whether hosted session `id` has a running child process.
pub(crate) fn session_running(world: &World, id: u64) -> bool {
    world
        .get_resource::<AgentSessions>()
        .and_then(|s| s.sessions.get(&id))
        .is_some_and(|s| s.process.is_some())
}

/// Enriched snapshot for hosted session `id`.
pub(crate) fn session_snapshot(world: &World, id: u64) -> Option<Value> {
    let budget_text = session_budget_text(world);
    let mut snap = world
        .get_resource::<AgentSessions>()?
        .sessions
        .get(&id)?
        .snapshot(&budget_text);
    crate::agent_turns::enrich_session_snapshot(world, id, &mut snap);
    Some(snap)
}

/// Appends a system note to hosted session `id` and flushes its transcript.
pub(crate) fn record_system_note(world: &mut World, id: u64, text: &str) {
    if let Some(mut sessions) = world.get_resource_mut::<AgentSessions>()
        && let Some(session) = sessions.sessions.get_mut(&id)
    {
        session.record("system", text);
        session.flush_history();
    }
}

/// Sends a retried user message to hosted session `id`, attaching `retry_of` only when given.
pub(crate) fn send_retry_message(
    world: &mut World,
    id: u64,
    text: &str,
    new_turn: u64,
    retry_of: Option<u64>,
) -> Result<(), RpcError> {
    let mut sessions = world.get_resource_or_insert_with::<AgentSessions>(Default::default);
    let session = sessions
        .sessions
        .get_mut(&id)
        .ok_or_else(|| error("session_not_found", "No such agent session"))?;
    let mut payload = json!({"kind": "message", "text": text, "mode": session.mode});
    if let Some(retry_of) = retry_of
        && let Some(map) = payload.as_object_mut()
    {
        map.insert("retry_of".into(), json!(retry_of));
    }
    session.send(payload)?;
    session.record_with_turn("user", text, Some(new_turn));
    session.flush_history();
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::editor_prefs::{EditorPreferences, PrefValue};
    use crate::selection::Selection;
    use regia_agent::protocol::{Request, Response};
    use regia_app::prelude::*;
    use std::process::Command as ProcessCommand;
    use std::time::Duration;

    const HANG_GUARD: Duration = Duration::from_secs(90);

    pub(crate) struct Harness {
        pub(crate) app: App,
        events: mpsc::Receiver<()>,
        root: PathBuf,
    }

    impl Harness {
        pub(crate) fn new() -> Self {
            let root = regia_test_utils::unique_temp_dir("agent-sessions");
            std::fs::create_dir_all(&root).expect("project");
            std::fs::write(root.join("Regia.toml"), "[agent]\nseat = \"drive\"\n").expect("manifest");
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            app.init_resource::<Selection>();
            app.insert_resource(crate::agent_ext::EditorProject {
                root: Some(root.clone()),
            });
            app.insert_resource(regia_agent::AgentSettings {
                project_dir: Some(root.clone()),
            });
            app.add_plugins(regia_scene::ScenePlugin);
            app.add_plugins(regia_agent::AgentPlugin);
            app.finish_plugins();
            app.update();
            let mut permissions = regia_agent::AgentPermissions::default();
            permissions.config.permissions.insert("tools".into());
            permissions.config.rate_limit_per_second = 10_000;
            app.insert_resource(permissions);
            crate::agent_ext::install(app.world_mut());
            let (tx, events) = mpsc::channel();
            app.insert_resource(AgentSessions {
                sessions: BTreeMap::new(),
                tokens: ToolTokens::default(),
                server: None,
                wake: Some(Arc::new(move || {
                    let _ = tx.send(());
                })),
                held: None,
                restored: None,
            });
            let mut prefs = EditorPreferences::default();
            let executable = std::env::current_exe().expect("test binary");
            prefs.set("agents.commands", &PrefValue::Text(json!([{
                "name":"Fixture", "command":[executable, "--exact", "agent_sessions::tests::fake_agent", "--ignored", "--nocapture", "--test-threads=1"]
            }]).to_string())).expect("preference");
            app.insert_resource(prefs);
            Self { app, events, root }
        }
        pub(crate) fn call(&mut self, params: Value) -> Value {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (reply, answer) = crossbeam_channel::bounded(1);
            tx.send(regia_agent::server::Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: "editor.agent_sessions".into(),
                    params,
                },
                reply,
            })
            .expect("request");
            self.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
            self.app.update();
            let Response { result, error, .. } = answer.try_recv().expect("dispatcher answered");
            assert!(error.is_none(), "{error:?}");
            result.expect("result")
        }
        pub(crate) fn start(&mut self, mode: Mode) -> u64 {
            let id = self.call(json!({"action":"start", "command":"Fixture", "mode":mode}))["id"]
                .as_u64()
                .expect("session id");
            self.wait_for(id, "ready");
            id
        }
        pub(crate) fn wait_for(&mut self, id: u64, text: &str) {
            loop {
                tick(self.app.world_mut());
                let sessions = self.app.world().resource::<AgentSessions>();
                let session = sessions.sessions.get(&id).expect("session");
                if session
                    .messages
                    .iter()
                    .any(|message| message.role != "user" && message.text.contains(text))
                {
                    return;
                }
                assert!(
                    session.process.is_some(),
                    "agent stopped while waiting for {text}: {}",
                    session.snapshot("")
                );
                assert!(
                    self.events.recv_timeout(HANG_GUARD).is_ok(),
                    "child or socket wake (hang guard) while waiting for {text}: {}",
                    session.snapshot("")
                );
            }
        }
        fn send(&mut self, id: u64, text: Value) {
            self.call(json!({"action":"send", "session":id, "text":text.to_string()}));
        }
        /// Has the fixture child call `method` and returns its answer line (`reply:…` or
        /// `refused:…`), the first agent answer after the request.
        pub(crate) fn child_call(&mut self, id: u64, method: &str, params: Value) -> String {
            let before = self.app.world().resource::<AgentSessions>().sessions[&id]
                .messages
                .len();
            self.send(id, json!({"method":method, "params":params}));
            loop {
                tick(self.app.world_mut());
                let sessions = self.app.world().resource::<AgentSessions>();
                let session = sessions.sessions.get(&id).expect("session");
                if let Some(answer) = session.messages.iter().skip(before).find(|m| {
                    m.role == "agent" && (m.text.starts_with("reply:") || m.text.starts_with("refused:"))
                }) {
                    return answer.text.clone();
                }
                assert!(
                    session.process.is_some(),
                    "agent stopped: {}",
                    session.snapshot("")
                );
                self.events
                    .recv_timeout(HANG_GUARD)
                    .expect("child or socket wake (hang guard)");
            }
        }
    }

    /// The level as a scene file: every entity with a guid, its name, hierarchy and components.
    pub(crate) fn scene(world: &mut World) -> regia_scene::prelude::SceneFile {
        regia_scene::prelude::snapshot_scene(world, &regia_scene::spawn::SnapshotFilter::default())
            .expect("scene snapshot")
    }

    fn undo_depth(world: &World) -> usize {
        world
            .get_resource::<crate::command::UndoStack>()
            .map_or(0, crate::command::UndoStack::undo_depth)
    }

    pub(crate) fn named(world: &mut World, name: &str) -> usize {
        scene(world)
            .entities
            .iter()
            .filter(|e| e.name.as_deref() == Some(name))
            .count()
    }
    impl Drop for Harness {
        fn drop(&mut self) {
            self.app.world_mut().remove_resource::<AgentSessions>();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn emit(value: Value) {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{value}").expect("fixture output");
        out.flush().expect("flush");
    }

    /// A Rust-only stand-in for a user-supplied agent executable. The harness starts this test
    /// as a child, so its stdin/stdout, environment and protocol client are all real.
    #[test]
    #[ignore = "child-process fixture, launched by the session tests"]
    fn fake_agent() {
        if std::env::var_os("REGIA_AGENT_LINE_PROTOCOL").is_none() {
            return;
        }
        let (mut client, _) =
            regia_agent::client::Client::connect_tool_from_env().expect("private session connection");
        // libtest prints its test name before calling us; begin on a fresh protocol line.
        println!();
        emit(json!({"kind":"message", "text":"ready"}));
        let mut descendants = Vec::new();
        for line in std::io::stdin().lock().lines() {
            let line = line.expect("input");
            let value: Value = serde_json::from_str(&line).expect("JSON input");
            if value["kind"] != "message" {
                continue;
            }
            let text = value["text"].as_str().expect("message text");
            let request: Value = serde_json::from_str(text).expect("fixture request");
            if request["fixture"] == "question" {
                emit(json!({"kind":"question", "text":"Which level?"}));
                continue;
            }
            if request["fixture"] == "blank_question" {
                emit(json!({"kind":"question", "text":""}));
                emit(json!({"kind":"question", "text":" \t "}));
                emit(json!({"kind":"message", "text":"still alive"}));
                continue;
            }
            if request["fixture"] == "oversized_question" {
                emit(json!({"kind":"question", "text":"x".repeat(MAX_TEXT + 1)}));
                continue;
            }
            if request["fixture"] == "finish" {
                break;
            }
            if request["fixture"] == "plan" {
                let mut steps = vec![
                    "Select the test entity".to_owned(),
                    "Inspect the selection".to_owned(),
                ];
                let count = request["steps"].as_u64().unwrap_or(2).min(MAX_STEPS as u64);
                steps.extend((2..count).map(|step| format!("Review step {}", step + 1)));
                emit(json!({"kind":"plan", "steps":steps}));
                continue;
            }
            if request["fixture"] == "cwd" {
                let cwd = std::env::current_dir().expect("cwd");
                let cwd = std::fs::canonicalize(cwd).expect("canonical cwd");
                emit(json!({"kind":"message", "text":format!("cwd:{}", cwd.display())}));
                continue;
            }
            if request["fixture"] == "oversized" {
                println!("{}", "x".repeat(MAX_LINE + 1));
                std::io::stdout().flush().expect("flush oversized line");
                continue;
            }
            if request["fixture"] == "invalid_plan" {
                emit(json!({"kind":"plan", "steps":"not a checklist"}));
                continue;
            }
            if request["fixture"] == "descendant" {
                let descendant = ProcessCommand::new(std::env::current_exe().expect("test binary"))
                    .args([
                        "--exact",
                        "agent_sessions::tests::fake_descendant",
                        "--ignored",
                        "--nocapture",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("descendant");
                emit(json!({"kind":"message", "text":format!("descendant:{}", descendant.id())}));
                // Keep the child handle alive until the parent is killed; the session owns the group.
                descendants.push(descendant);
                continue;
            }
            if request["fixture"] == "env" {
                // X-05 (ADR-11306): all variable names, including platform bootstrap names.
                // Values never leave the fixture.
                let mut names: Vec<_> = std::env::vars_os()
                    .map(|(key, _)| key.to_string_lossy().into_owned())
                    .collect();
                names.sort();
                emit(json!({"kind":"message", "text":format!("env:{}", json!(names))}));
                continue;
            }
            if request["fixture"] == "usage_lines" {
                if let Some(lines) = request["lines"].as_array() {
                    for line in lines {
                        emit(line.clone());
                    }
                }
                let marker = request["marker"].as_str().unwrap_or("usage-ready");
                emit(json!({"kind":"message", "text":marker}));
                continue;
            }
            if request["fixture"] == "bad_usage" {
                emit(json!({"kind":"usage", "input_tokens":"nope"}));
                emit(json!({"kind":"message", "text":"should-not-arrive"}));
                continue;
            }
            if request["fixture"] == "credential" {
                emit(
                    json!({"kind":"message", "text":std::env::var(regia_agent::scope::TOKEN_ENV).expect("token")}),
                );
                continue;
            }
            let method = request["method"].as_str().expect("method");
            let result = client.call(method, request["params"].clone());
            emit(
                json!({"kind":"message", "text": match result { Ok(value) => format!("reply:{value}"), Err(error) => format!("refused:{error}") }}),
            );
        }
        for mut child in descendants {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[test]
    fn agent_sessions_fake_child_selects_in_act_and_is_refused_in_ask() {
        let mut h = Harness::new();
        let entity = h.app.world_mut().spawn_empty().id();
        let id = h.start(Mode::Ask);
        h.send(
            id,
            json!({"method":"editor.select", "params":{"entities":[entity.to_bits()]}}),
        );
        h.wait_for(id, "F0012");
        assert!(h.app.world().resource::<Selection>().is_empty());
        h.call(json!({"action":"mode", "session":id, "mode":"act"}));
        h.send(
            id,
            json!({"method":"editor.select", "params":{"entities":[entity.to_bits()]}}),
        );
        h.wait_for(id, "reply:");
        assert!(!h.app.world().resource::<Selection>().is_empty());
        let session = &h.app.world().resource::<AgentSessions>().sessions[&id];
        assert!(
            session
                .messages
                .iter()
                .any(|m| m.role == "agent" && m.mode == Mode::Ask && m.text.contains("F0012"))
        );
        assert!(
            session
                .messages
                .iter()
                .any(|m| m.role == "agent" && m.mode == Mode::Act && m.text.starts_with("reply:"))
        );
    }

    #[test]
    fn agent_sessions_plan_requires_owner_approval_even_after_mode_change() {
        let mut h = Harness::new();
        let entity = h.app.world_mut().spawn_empty().id();
        let id = h.start(Mode::Act);
        h.send(id, json!({"fixture":"plan"}));
        h.wait_for(id, "Select the test entity");
        h.call(json!({"action":"mode", "session":id, "mode":"ask"}));
        h.call(json!({"action":"mode", "session":id, "mode":"act"}));
        h.send(
            id,
            json!({"method":"editor.select", "params":{"entities":[entity.to_bits()]}}),
        );
        h.wait_for(id, "session_plan_pending");
        assert!(h.app.world().resource::<Selection>().is_empty());
        h.send(id, json!({"method":"editor.agent_sessions", "params":{"action":"send", "session":id, "approve_plan":true}}));
        h.wait_for(id, "session_owner_only");
        h.call(json!({"action":"send", "session":id, "approve_plan":true}));
        h.send(
            id,
            json!({"method":"editor.select", "params":{"entities":[entity.to_bits()]}}),
        );
        h.wait_for(id, "reply:");
        assert!(!h.app.world().resource::<Selection>().is_empty());
    }

    #[test]
    fn agent_sessions_propose_stages_files_and_refuses_live_edits() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        h.send(id, json!({"method":"review.propose", "params":{"reason":"Test change", "changes":[{"path":"note.txt", "text":"proposed"}]}}));
        h.wait_for(id, "reply:");
        assert!(!h.root.join("note.txt").exists());
        let ids: Vec<u64> = regia_agent::review::queue(h.app.world_mut())
            .pending()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids.len(), 1);
        // P-369 (ADR-8375): a live editor edit is staged, never applied, until the maintainers decide;
        // calls that cannot be staged (outside editor.*, or history control) stay refused.
        let entity = h.app.world_mut().spawn_empty().id();
        let select = h.child_call(id, "editor.select", json!({"entities":[entity.to_bits()]}));
        assert!(select.contains("\"staged\":true"), "{select}");
        assert!(h.app.world().resource::<Selection>().is_empty());
        let undo = h.child_call(id, "editor.undo", json!({}));
        assert!(undo.contains("seat_staging_unsupported"), "{undo}");
        crate::agent_changes::decide(h.app.world_mut(), &json!({"ids":ids}), true).expect("owner accepts");
        assert_eq!(
            std::fs::read_to_string(h.root.join("note.txt")).expect("accepted file"),
            "proposed"
        );
    }

    #[test]
    fn agent_sessions_cwd_private_history_stop_and_revocation() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        h.send(id, json!({"fixture":"cwd"}));
        // Canonicalize both sides: Unix paths may resolve symlinks, and Windows canonical
        // paths carry an extended-length prefix that a raw current directory need not have.
        let root = std::fs::canonicalize(&h.root).expect("canonical root");
        h.wait_for(id, &format!("cwd:{}", root.display()));
        h.send(id, json!({"fixture":"credential"}));
        h.wait_for(id, "[redacted]");
        let (token, tokens, history) = {
            let sessions = h.app.world().resource::<AgentSessions>();
            let session = &sessions.sessions[&id];
            (
                session.token.clone(),
                sessions.tokens.clone(),
                session.history.clone(),
            )
        };
        let stopped = h.call(json!({"action":"stop", "session":id}));
        assert_eq!(stopped["running"], false);
        assert!(!tokens.is_live(id));
        let history = std::fs::read_to_string(history).expect("history flushed on stop");
        assert!(history.contains("[redacted]"));
        assert!(!history.contains(&token));
        assert!(
            history
                .lines()
                .all(|line| serde_json::from_str::<Value>(line).is_ok())
        );
        // An idle tick does not create a new session, write history, or request a repaint.
        while h.events.try_recv().is_ok() {}
        tick(h.app.world_mut());
        assert!(h.events.try_recv().is_err());
    }

    #[test]
    fn agent_sessions_short_credentials_are_omitted_without_expanding_text() {
        let mut h = Harness::new();
        let id = h.start(Mode::Ask);
        h.app
            .world_mut()
            .resource_mut::<AgentSessions>()
            .sessions
            .get_mut(&id)
            .expect("session")
            .secrets
            .push("a".into());
        h.send(id, json!({"fixture":"cwd"}));
        h.wait_for(id, "[credential-bearing text omitted]");
        h.call(json!({"action":"stop", "session":id}));
        let sessions = h.app.world().resource::<AgentSessions>();
        let history = std::fs::read_to_string(&sessions.sessions[&id].history).expect("history");
        let root = std::fs::canonicalize(&h.root).expect("canonical root");
        assert!(!history.contains(&format!("cwd:{}", h.root.display())));
        assert!(!history.contains(&format!("cwd:{}", root.display())));
    }

    #[test]
    fn agent_sessions_project_permissions_still_override_act() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        h.app
            .world_mut()
            .resource_mut::<regia_agent::AgentPermissions>()
            .config
            .permissions
            .remove("edit_scene");
        h.send(id, json!({"method":"editor.select", "params":{"entities":[]}}));
        h.wait_for(id, "F0012");
    }

    #[test]
    fn agent_sessions_credentials_are_refused_before_preferences_can_persist() {
        let mut prefs = EditorPreferences::default();
        assert!(
            prefs
                .set(
                    "agents.commands",
                    &PrefValue::Text(r#"[{"name":"Bad","command":["agent","--api-key=credential"]}]"#.into())
                )
                .is_err()
        );
        assert_eq!(prefs.text("agents.commands"), "");
    }
    #[test]
    #[ignore = "grandchild fixture, launched by the process-tree test"]
    fn fake_descendant() {
        if std::env::var_os("REGIA_AGENT_LINE_PROTOCOL").is_none() {
            return;
        }
        loop {
            std::thread::park();
        }
    }

    /// The four variables a hosted agent needs from the editor (X-05, ADR-11306); the book's
    /// agent-panel page tells a sandbox launcher to pass exactly these through.
    const SESSION_ENV: [&str; 4] = [
        "REGIA_AGENT_LINE_PROTOCOL",
        regia_agent::scope::ENDPOINT_ENV,
        regia_agent::scope::ID_ENV,
        regia_agent::scope::TOKEN_ENV,
    ];

    /// A stand-in for a platform sandbox launcher configured as the agent command (X-05): it
    /// starts the real agent fixture with a cleared environment that keeps only `SESSION_ENV`
    /// (plus `SystemRoot` on Windows, which its socket stack needs) and shares its stdin and
    /// stdout, as a launcher must.
    #[test]
    #[ignore = "child-process fixture, launched by the X-05 wrapper test"]
    fn fake_sandbox_launcher() {
        if std::env::var_os("REGIA_AGENT_LINE_PROTOCOL").is_none() {
            return;
        }
        let kept: Vec<_> = std::env::vars_os()
            .filter(|(key, _)| {
                let key = key.to_string_lossy();
                SESSION_ENV
                    .iter()
                    .any(|name| key == *name || (cfg!(windows) && key.eq_ignore_ascii_case(name)))
                    || (cfg!(windows) && key.eq_ignore_ascii_case("SystemRoot"))
            })
            .collect();
        // The session stops the whole process group or job, so this launcher and the agent end
        // together; the exit status of a stopped agent says nothing here.
        let _ = ProcessCommand::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "agent_sessions::tests::fake_agent",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            // A negative control: removing env_clear must expose this extra REGIA_* name,
            // even when the test runner happens to have a minimal environment itself.
            .env("REGIA_X05_LAUNCHER_CANARY", "must_be_cleared")
            .env_clear()
            .envs(kept)
            .status();
    }

    /// X-05 (ADR-11306): modes constrain the agent connection, not the OS, and the book tells a
    /// user who wants OS confinement to configure a sandbox launcher as the command. This proves
    /// that recipe's contract: a launcher that clears the environment down to the four session
    /// variables still reaches the private loopback endpoint, and Ask and Act still decide what
    /// the agent may do through Regia.
    #[test]
    fn x05_a_launcher_that_clears_the_environment_keeps_the_connection_and_the_modes() {
        let mut h = Harness::new();
        let executable = std::env::current_exe().expect("test binary");
        h.app
            .world_mut()
            .resource_mut::<EditorPreferences>()
            .set(
                "agents.commands",
                &PrefValue::Text(
                    json!([{
                        "name":"Fixture", "command":[executable, "--exact", "agent_sessions::tests::fake_sandbox_launcher", "--ignored", "--nocapture", "--test-threads=1"]
                    }])
                    .to_string(),
                ),
            )
            .expect("preference");
        let entity = h.app.world_mut().spawn_empty().id();
        let id = h.start(Mode::Ask);

        h.send(id, json!({"fixture":"env"}));
        h.wait_for(id, "env:");
        let env = h.app.world().resource::<AgentSessions>().sessions[&id]
            .messages
            .iter()
            .find_map(|m| m.text.strip_prefix("env:").map(str::to_owned))
            .expect("env report");
        let mut actual: Vec<String> = serde_json::from_str(&env).expect("environment name list");
        let mut expected: Vec<String> = SESSION_ENV.iter().map(|name| (*name).to_owned()).collect();
        if cfg!(target_os = "macos") {
            // CoreFoundation supplies this startup variable after the environment is cleared.
            expected.push("__CF_USER_TEXT_ENCODING".to_owned());
        }
        if cfg!(windows) {
            expected.push("SystemRoot".to_owned());
            // Windows environment names are case-insensitive; check every name, including
            // SystemRoot, without depending on the parent process's spelling.
            actual.iter_mut().for_each(|name| name.make_ascii_lowercase());
            expected.iter_mut().for_each(|name| name.make_ascii_lowercase());
        }
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "the agent saw {env}");

        let refused = h.child_call(id, "editor.select", json!({"entities":[entity.to_bits()]}));
        assert!(
            refused.contains("F0012"),
            "Ask still refuses a selection: {refused}"
        );
        assert!(h.app.world().resource::<Selection>().is_empty());
        h.call(json!({"action":"mode", "session":id, "mode":"act"}));
        let selected = h.child_call(id, "editor.select", json!({"entities":[entity.to_bits()]}));
        assert!(selected.starts_with("reply:"), "Act runs it: {selected}");
        assert!(!h.app.world().resource::<Selection>().is_empty());

        let stopped = h.call(json!({"action":"stop", "session":id}));
        assert_eq!(stopped["running"], false);
        assert!(!h.app.world().resource::<AgentSessions>().tokens.is_live(id));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn agent_sessions_stop_kills_the_descendant_tree() {
        let mut h = Harness::new();
        let id = h.start(Mode::Ask);
        h.send(id, json!({"fixture":"descendant"}));
        h.wait_for(id, "descendant:");
        let session = &h.app.world().resource::<AgentSessions>().sessions[&id];
        let pid = session
            .messages
            .iter()
            .find_map(|m| m.text.strip_prefix("descendant:"))
            .expect("pid")
            .parse::<u32>()
            .expect("numeric pid");
        let running = move || regia_test_utils::process::process_running(pid);
        assert!(running(), "grandchild alive before Stop");
        h.call(json!({"action":"stop", "session":id}));
        let (tx, rx) = mpsc::channel();
        let watcher = std::thread::spawn(move || {
            while running() {
                std::thread::yield_now();
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(HANG_GUARD)
            .expect("grandchild terminated (hang guard, not a performance budget)");
        watcher.join().expect("watcher");
    }

    #[test]
    fn agent_sessions_invalid_output_revokes_and_stops() {
        for fixture in ["oversized", "invalid_plan"] {
            let mut h = Harness::new();
            let id = h.start(Mode::Act);
            h.send(id, json!({"fixture":fixture}));
            loop {
                tick(h.app.world_mut());
                let sessions = h.app.world().resource::<AgentSessions>();
                if sessions.sessions[&id].process.is_none() {
                    assert!(!sessions.tokens.is_live(id));
                    break;
                }
                h.events.recv_timeout(HANG_GUARD).expect("output failure wake");
            }
        }
    }

    #[test]
    fn agent_sessions_token_cannot_reconnect_after_stop() {
        let mut h = Harness::new();
        let id = h.start(Mode::Ask);
        let sessions = h.app.world().resource::<AgentSessions>();
        let token = sessions.sessions[&id].token.clone();
        let url = format!("ws://{}", sessions.server.as_ref().expect("listener").addr);
        h.call(json!({"action":"stop", "session":id}));
        assert!(regia_agent::client::Client::connect(&url, &token).is_err());
    }
    #[test]
    fn agent_sessions_output_overflow_is_a_fail_closed_signal() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let failed = AtomicBool::new(false);
        notify(
            &tx,
            ChildEvent::Output(Output::Message { text: "one".into() }),
            &None,
            &failed,
        );
        assert!(!failed.load(Ordering::Acquire));
        notify(
            &tx,
            ChildEvent::Output(Output::Plan {
                steps: vec!["Do not drop this gate".into()],
            }),
            &None,
            &failed,
        );
        assert!(
            failed.load(Ordering::Acquire),
            "losing a Plan must close the session, never silently allow edits"
        );
    }

    #[test]
    fn agent_sessions_bounded_output_drain_wakes_the_next_frame() {
        let mut h = Harness::new();
        let id = h.start(Mode::Ask);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&wakes);
        let (tx, rx) = mpsc::sync_channel(16);
        for index in 0..9 {
            tx.send(ChildEvent::Output(Output::Message {
                text: format!("queued-{index}"),
            }))
            .expect("fixture queue");
        }
        {
            let mut sessions = h.app.world_mut().resource_mut::<AgentSessions>();
            sessions.wake = Some(Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            }));
            sessions
                .sessions
                .get_mut(&id)
                .expect("session")
                .process
                .as_mut()
                .expect("child")
                .events = Mutex::new(rx);
        }
        tick(h.app.world_mut());
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            1,
            "a bounded drain must schedule its remaining output"
        );
        tick(h.app.world_mut());
        assert!(
            h.app.world().resource::<AgentSessions>().sessions[&id]
                .messages
                .iter()
                .any(|message| message.text == "queued-8")
        );
        tick(h.app.world_mut());
        assert_eq!(wakes.load(Ordering::Relaxed), 1, "an idle tick does not repaint");
    }

    #[test]
    #[cfg(unix)]
    fn agent_sessions_non_utf8_history_path_is_safe_to_display() {
        use std::os::unix::ffi::OsStringExt as _;
        let mut h = Harness::new();
        let root = h
            .root
            .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
        match std::fs::create_dir_all(&root) {
            // macOS file systems refuse a name that is not UTF-8 (EILSEQ, 92): no such project folder can
            // exist there, so there is nothing to display (ADR-8784).
            Err(e) if cfg!(target_os = "macos") && e.raw_os_error() == Some(92) => {
                println!("the file system refuses non-UTF-8 names: {e}");
                return;
            }
            made => made.expect("project"),
        }
        h.app
            .world_mut()
            .resource_mut::<crate::agent_ext::EditorProject>()
            .root = Some(root.clone());
        h.app
            .world_mut()
            .resource_mut::<regia_agent::AgentSettings>()
            .project_dir = Some(root.clone());
        h.start(Mode::Ask);
        let reply = h.call(json!({"action":"list"}));
        assert!(
            reply["sessions"][0]["history"]
                .as_str()
                .expect("display path")
                .starts_with(root.to_string_lossy().as_ref())
        );
        assert!(root.join(".regia/agent_sessions").is_dir());
    }

    /// A plan queued behind a full stdout drain must close the mutation gate
    /// before a call the child sent after it can run.
    #[test]
    fn agent_sessions_plan_behind_a_full_drain_closes_the_gate_before_dispatch() {
        let mut h = Harness::new();
        let entity = h.app.world_mut().spawn_empty().id();
        let id = h.start(Mode::Act);
        let (tx, rx) = mpsc::sync_channel(16);
        for index in 0..8 {
            tx.send(ChildEvent::Output(Output::Message {
                text: format!("chatter-{index}"),
            }))
            .expect("fixture queue");
        }
        tx.send(ChildEvent::Output(Output::Plan {
            steps: vec!["Wait for the owner".into()],
        }))
        .expect("fixture queue");
        let (requests, inbox) = crossbeam_channel::bounded(4);
        let (reply, answer) = crossbeam_channel::bounded(1);
        let mut scope = ToolScope::new(
            "hosted-agent:Fixture",
            [
                Permission::Read,
                Permission::EditScene,
                Permission::Assets,
                Permission::Play,
            ],
            vec!["*".into()],
        );
        scope.id = id;
        requests
            .send(regia_agent::scope::ScopedInbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(7)),
                    method: "editor.select".into(),
                    params: json!({"entities":[entity.to_bits()]}),
                },
                reply,
                scope: Arc::new(scope),
            })
            .expect("queued call");
        {
            let mut sessions = h.app.world_mut().resource_mut::<AgentSessions>();
            sessions.server.as_mut().expect("listener").inbox = inbox;
            sessions
                .sessions
                .get_mut(&id)
                .expect("session")
                .process
                .as_mut()
                .expect("child")
                .events = Mutex::new(rx);
        }
        tick(h.app.world_mut());
        assert!(
            h.app.world().resource::<Selection>().is_empty(),
            "a call queued behind an unread plan ran before the plan closed the gate"
        );
        tick(h.app.world_mut());
        let Response { error, .. } = answer
            .try_recv()
            .expect("held call answered after the plan was read");
        let error = error.expect("the plan refuses the held call");
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("session_plan_pending")
        );
        assert!(h.app.world().resource::<Selection>().is_empty());
        assert!(h.app.world().resource::<AgentSessions>().held.is_none());
    }

    #[test]
    fn audit_row_links_approved_staged_calls_to_the_group_entry() {
        let mut h = Harness::new();
        let session = h.start(Mode::Propose);
        h.child_call(session, "editor.spawn", json!({"name":"Audited proposal one"}));
        h.child_call(session, "editor.spawn", json!({"name":"Audited proposal two"}));
        h.call(json!({"action":"staged", "session":session, "approve":true}));
        let entry = h
            .app
            .world()
            .resource::<crate::command::UndoStack>()
            .top_entry_id()
            .expect("group entry");
        let text = std::fs::read_to_string(h.root.join(".regia/agent/audit.jsonl")).expect("audit");
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON"))
            .filter(|row: &Value| row["method"] == "editor.spawn" && row["outcome"] == "ok")
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row["undo_entry"] == entry), "{rows:?}");
        let staged: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON"))
            .filter(|row: &Value| row["method"] == "editor.spawn" && row["outcome"] == "staged")
            .collect();
        assert_eq!(staged.len(), 2, "each proposal has a distinct staging audit");
        assert!(staged.iter().all(|row| row["undo_entry"].is_null()), "{staged:?}");
        match regia_agent::call_local(h.app.world_mut(), "editor.undo_to", json!({"entry":entry}), None) {
            regia_agent::LocalReply::Done(Ok(_)) => {}
            other => panic!("cannot undo the audited proposal: {other:?}"),
        }
        assert_eq!(named(h.app.world_mut(), "Audited proposal one"), 0);
        assert_eq!(named(h.app.world_mut(), "Audited proposal two"), 0);
    }

    #[test]
    fn audit_row_has_undo_entry_and_undo_to_reverts_that_call() {
        let mut h = Harness::new();
        let call = |h: &mut Harness, method: &str, params: Value| match regia_agent::call_local(
            h.app.world_mut(),
            method,
            params,
            Some("toolset-audit-test"),
        ) {
            regia_agent::LocalReply::Done(result) => result.expect("agent call"),
            regia_agent::LocalReply::Pending(_) => panic!("unexpected deferred call"),
        };
        let before = undo_depth(h.app.world());
        let created = call(&mut h, "editor.spawn", json!({"name":"Audit crate"}));
        let entry = h
            .app
            .world()
            .resource::<crate::command::UndoStack>()
            .top_entry_id()
            .expect("entry");
        let text = std::fs::read_to_string(h.root.join(".regia/agent/audit.jsonl")).expect("audit");
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON"))
            .collect();
        let row = rows
            .iter()
            .rev()
            .find(|row| row["method"] == "editor.spawn")
            .expect("spawn audit");
        assert_eq!(row["undo_entry"], entry);
        let history = call(&mut h, "editor.history", json!({}));
        assert!(
            history["entries"]
                .as_array()
                .expect("history")
                .iter()
                .any(|row| row["entry"] == entry)
        );
        call(&mut h, "editor.undo_to", json!({"entry":entry}));
        assert_eq!(undo_depth(h.app.world()), before);
        let entity = created["entity"].as_u64().expect("entity");
        assert!(
            h.app
                .world()
                .get_entity(regia_ecs::ecs::entity::Entity::from_bits(entity))
                .is_err()
        );
        let next = call(&mut h, "editor.spawn", json!({"name":"New branch"}));
        assert!(next["entity"].is_number());
        assert!(
            h.app
                .world()
                .resource::<crate::command::UndoStack>()
                .top_entry_id()
                .expect("new id")
                > entry
        );
        h.app
            .world_mut()
            .insert_resource(crate::command::UndoStack::new());
        call(&mut h, "editor.spawn", json!({"name":"Fresh history"}));
        assert!(
            h.app
                .world()
                .resource::<crate::command::UndoStack>()
                .top_entry_id()
                .expect("fresh id")
                > entry
        );
        match regia_agent::call_local(h.app.world_mut(), "editor.undo_to", json!({"entry":entry}), None) {
            regia_agent::LocalReply::Done(Err(error)) => {
                assert_eq!(error.data.expect("data")["code"], "F0003")
            }
            other => panic!("old audit id resolved in a replaced history: {other:?}"),
        }
    }

    #[test]
    fn agent_panel_question_attention_is_notified_once_and_acknowledged() {
        let mut h = Harness::new();
        let id = h.start(Mode::Ask);
        h.send(id, json!({"fixture":"question"}));
        h.wait_for(id, "Which level?");
        assert_eq!(attention_count(h.app.world()), 1);
        assert!(take_notification(h.app.world_mut()).is_some());
        assert!(take_notification(h.app.world_mut()).is_none());
        h.call(json!({"action":"acknowledge", "session":id}));
        assert_eq!(attention_count(h.app.world()), 0);
        h.send(id, json!({"fixture":"finish"}));
        h.wait_for(id, "Agent ended");
        assert_eq!(attention_count(h.app.world()), 1);
        assert!(take_notification(h.app.world_mut()).is_some());
    }

    #[test]
    fn agent_sessions_blank_question_is_ignored_and_keeps_session_alive() {
        let mut h = Harness::new();
        let id = h.start(Mode::Ask);
        h.send(id, json!({"fixture":"blank_question"}));
        h.wait_for(id, "still alive");
        {
            let sessions = h.app.world().resource::<AgentSessions>();
            let session = &sessions.sessions[&id];
            assert!(
                session.process.is_some(),
                "blank question must not stop the session: {}",
                session.snapshot("")
            );
            assert!(
                sessions.tokens.is_live(id),
                "blank question must not revoke the session token"
            );
            assert!(
                !session
                    .messages
                    .iter()
                    .any(|m| m.role == "agent" && m.text.trim().is_empty()),
                "blank question must not be recorded: {}",
                session.snapshot("")
            );
        }
        assert_eq!(attention_count(h.app.world()), 0);
        assert!(take_notification(h.app.world_mut()).is_none());

        // Oversized questions still fault and revoke the token, matching oversized messages.
        h.send(id, json!({"fixture":"oversized_question"}));
        loop {
            tick(h.app.world_mut());
            let sessions = h.app.world().resource::<AgentSessions>();
            if sessions.sessions[&id].process.is_none() {
                assert!(!sessions.tokens.is_live(id));
                break;
            }
            h.events
                .recv_timeout(HANG_GUARD)
                .expect("oversized question fault wake");
        }
    }

    #[test]
    fn agent_panel_attention_on_staged_calls() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        assert_eq!(
            h.call(json!({"action":"list"}))["sessions"][0]["attention"],
            false
        );
        h.child_call(id, "editor.spawn", json!({"name":"Attention crate"}));
        assert_eq!(h.call(json!({"action":"list"}))["sessions"][0]["attention"], true);
    }

    /// P-369 (ADR-8375): a Propose session's live `editor.spawn` is staged with a preview of
    /// what it would touch; the world, the undo history and the selection stay as they were.
    #[test]
    fn propose_mode_stages_a_spawn_without_changing_the_world() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let before = scene(h.app.world_mut());
        let depth = undo_depth(h.app.world());
        let answer = h.child_call(id, "editor.spawn", json!({"name":"Staged crate"}));
        assert!(
            answer.starts_with("reply:"),
            "the call was staged, not refused: {answer}"
        );
        let reply: Value = serde_json::from_str(answer.trim_start_matches("reply:")).expect("JSON reply");
        assert_eq!(reply["staged"], true, "{reply}");
        assert_eq!(scene(h.app.world_mut()), before, "staging changed the scene");
        assert_eq!(undo_depth(h.app.world()), depth, "staging pushed an undo entry");
        let state = h.call(json!({"action":"list"}));
        let staged = state["sessions"][0]["staged"].as_array().expect("staged list");
        assert_eq!(staged.len(), 1, "{state}");
        assert_eq!(staged[0]["method"], "editor.spawn");
        assert_eq!(staged[0]["id"], reply["staged_id"]);
        let touches = staged[0]["preview"]["touches"].to_string();
        assert!(
            touches.contains("Staged crate"),
            "the preview names the new entity: {touches}"
        );
        // Read-only calls still run immediately.
        let read = h.child_call(id, "editor.history", json!({}));
        assert!(
            read.starts_with("reply:") && !read.contains("\"staged\""),
            "{read}"
        );
        // Calls outside editor.* stay refused in Propose.
        let scene_call = h.child_call(id, "scene.spawn", json!({"name":"Runtime"}));
        assert!(scene_call.contains("seat_staging_unsupported"), "{scene_call}");
        assert_eq!(scene(h.app.world_mut()), before);
    }

    /// P-369: approving runs the staged calls in order as one undo entry; one undo removes all.
    #[test]
    fn approving_runs_the_staged_calls_as_one_undo_step() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let before = scene(h.app.world_mut());
        let depth = undo_depth(h.app.world());
        for name in ["First staged", "Second staged"] {
            let answer = h.child_call(id, "editor.spawn", json!({"name":name}));
            assert!(answer.contains("\"staged\":true"), "{answer}");
        }
        let reply = h.call(json!({"action":"staged", "session":id, "approve":true}));
        assert_eq!(reply["staged"].as_array().map(Vec::len), Some(0), "{reply}");
        assert_eq!(named(h.app.world_mut(), "First staged"), 1);
        assert_eq!(named(h.app.world_mut(), "Second staged"), 1);
        assert_eq!(
            undo_depth(h.app.world()),
            depth + 1,
            "the approved calls are one undo entry"
        );
        assert!(crate::command::undo_world(h.app.world_mut()), "undo");
        assert_eq!(
            scene(h.app.world_mut()),
            before,
            "one undo reverts every approved call"
        );
        assert!(
            h.app.world().resource::<AgentSessions>().sessions[&id]
                .messages
                .iter()
                .any(|m| m.role == "user" && m.text.contains("Approved 2 staged calls"))
        );
    }

    /// KI-ED-112 (ADR-10216): a staged call names the entity an earlier staged call creates with
    /// `{"staged_ref": <staged_id>}`; approval substitutes the real id, in one undo entry.
    #[test]
    fn a_staged_call_can_name_the_entity_an_earlier_staged_call_creates() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let before = scene(h.app.world_mut());
        let depth = undo_depth(h.app.world());
        let parent = h.child_call(id, "editor.spawn", json!({"name":"Staged parent"}));
        let parent: Value = serde_json::from_str(parent.trim_start_matches("reply:")).expect("JSON");
        assert_eq!(parent["staged"], true, "{parent}");
        let child = h.child_call(
            id,
            "editor.spawn",
            json!({"name":"Staged child", "parent": {"staged_ref": parent["staged_id"]}}),
        );
        let child: Value = serde_json::from_str(child.trim_start_matches("reply:")).expect("JSON");
        assert_eq!(
            child["staged"], true,
            "a reference to an earlier staged call is staged: {child}"
        );
        assert!(
            child["preview"]["touches"].to_string().contains("staged call"),
            "the preview names the reference: {child}"
        );
        let reply = h.call(json!({"action":"staged", "session":id, "approve":true}));
        assert_eq!(reply["staged"].as_array().map(Vec::len), Some(0), "{reply}");
        let world = h.app.world_mut();
        let mut names = world.query::<(Entity, &regia_scene::prelude::Name)>();
        let mut find = |world: &World, wanted: &str| {
            names
                .iter(world)
                .find(|(_, name)| name.as_str() == wanted)
                .map(|(entity, _)| entity)
        };
        let parent_entity = find(world, "Staged parent").expect("parent spawned");
        let child_entity = find(world, "Staged child").expect("child spawned");
        assert_eq!(
            world.get::<ChildOf>(child_entity).map(ChildOf::parent),
            Some(parent_entity),
            "the child sits under the entity the first staged call made"
        );
        assert_eq!(undo_depth(world), depth + 1, "one undo entry");
        assert!(crate::command::undo_world(world), "undo");
        assert_eq!(scene(world), before, "one undo reverts both");
    }

    /// KI-ED-112: a reference that cannot resolve (unknown id, a call that creates nothing, a
    /// malformed placeholder) is refused when staged, and nothing is queued.
    #[test]
    fn a_bad_staged_ref_is_refused_when_staged() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let select = h.child_call(id, "editor.select", json!({"entities":[]}));
        let select: Value = serde_json::from_str(select.trim_start_matches("reply:")).expect("JSON");
        for (parent, why) in [
            (json!({"staged_ref": 99}), "names no staged call"),
            (json!({"staged_ref": select["staged_id"]}), "creates no entity"),
            (json!({"staged_ref": 1, "extra": 2}), "nothing else"),
        ] {
            let answer = h.child_call(id, "editor.spawn", json!({"name":"Orphan", "parent": parent}));
            assert!(answer.contains("session_staged_invalid"), "{why}: {answer}");
            assert!(answer.contains(why), "{why}: {answer}");
        }
        let state = h.call(json!({"action":"list"}));
        assert_eq!(
            state["sessions"][0]["staged"].as_array().map(Vec::len),
            Some(1),
            "{state}"
        );
    }

    /// KI-ED-112: a call that would fail at approval for its parameters (a missing required
    /// parameter, a wrong type) is refused to the agent when it is staged.
    #[test]
    fn a_malformed_staged_call_is_refused_when_staged_not_at_approval() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let wrong_type = h.child_call(id, "editor.spawn", json!({"name": 7}));
        assert!(
            wrong_type.contains("session_staged_invalid") && wrong_type.contains("`name` must be string"),
            "{wrong_type}"
        );
        let missing = h.child_call(id, "editor.reparent", json!({"entities": 5}));
        assert!(missing.contains("session_staged_invalid"), "{missing}");
        let state = h.call(json!({"action":"list"}));
        assert_eq!(
            state["sessions"][0]["staged"].as_array().map(Vec::len),
            Some(0),
            "nothing malformed is queued: {state}"
        );
    }

    /// P-369: rejecting discards the staged calls; the scene snapshot is unchanged.
    #[test]
    fn rejecting_leaves_the_world_unchanged() {
        let mut h = Harness::new();
        let entity = h.app.world_mut().spawn_empty().id();
        let id = h.start(Mode::Propose);
        let before = scene(h.app.world_mut());
        let depth = undo_depth(h.app.world());
        let spawn = h.child_call(id, "editor.spawn", json!({"name":"Rejected"}));
        assert!(spawn.contains("\"staged\":true"), "{spawn}");
        let select = h.child_call(id, "editor.select", json!({"entities":[entity.to_bits()]}));
        assert!(select.contains("\"staged\":true"), "{select}");
        let reply = h.call(json!({"action":"staged", "session":id, "approve":false}));
        assert_eq!(reply["staged"].as_array().map(Vec::len), Some(0), "{reply}");
        assert_eq!(scene(h.app.world_mut()), before, "rejecting changed the scene");
        assert_eq!(undo_depth(h.app.world()), depth);
        assert!(h.app.world().resource::<Selection>().is_empty());
        // The child is told; nothing it staged can run later.
        let error = {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (reply, answer) = crossbeam_channel::bounded(1);
            tx.send(regia_agent::server::Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: "editor.agent_sessions".into(),
                    params: json!({"action":"staged", "session":id, "approve":true}),
                },
                reply,
            })
            .expect("request");
            h.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
            h.app.update();
            answer
                .try_recv()
                .expect("answered")
                .error
                .expect("nothing is staged")
        };
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("session_bad_staged")
        );
        assert_eq!(scene(h.app.world_mut()), before);
    }

    /// Approve a subset by id; the rest stay staged in order until decided.
    #[test]
    fn agent_sessions_approving_one_staged_call_keeps_the_others() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let mut ids = Vec::new();
        for name in ["Keep A", "Run B", "Keep C"] {
            let answer = h.child_call(id, "editor.spawn", json!({"name":name}));
            let reply: Value = serde_json::from_str(answer.trim_start_matches("reply:")).expect("JSON reply");
            ids.push(reply["staged_id"].as_u64().expect("staged id"));
        }
        let reply = h.call(json!({"action":"staged", "session":id, "approve":true, "items":[ids[1]]}));
        let left: Vec<u64> = reply["staged"]
            .as_array()
            .expect("staged")
            .iter()
            .filter_map(|s| s["id"].as_u64())
            .collect();
        assert_eq!(left, vec![ids[0], ids[2]]);
        assert_eq!(named(h.app.world_mut(), "Run B"), 1);
        assert_eq!(named(h.app.world_mut(), "Keep A"), 0);
        let reply = h.call(json!({"action":"staged", "session":id, "approve":false, "items":[ids[2]]}));
        assert_eq!(reply["staged"].as_array().map(Vec::len), Some(1));
        h.call(json!({"action":"staged", "session":id, "approve":true}));
        assert_eq!(named(h.app.world_mut(), "Keep A"), 1);
        assert_eq!(named(h.app.world_mut(), "Keep C"), 0);
    }

    /// A failing approved call aborts the group: the calls before it are reverted.
    #[test]
    fn agent_sessions_a_failing_staged_call_reverts_the_group() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let before = scene(h.app.world_mut());
        let depth = undo_depth(h.app.world());
        assert!(
            h.child_call(id, "editor.spawn", json!({"name":"Reverted"}))
                .contains("\"staged\":true")
        );
        let bad = h.child_call(id, "editor.spawn", json!({"name":"Bad", "parent": u64::MAX}));
        assert!(bad.contains("\"staged\":true"), "{bad}");
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (reply, answer) = crossbeam_channel::bounded(1);
        tx.send(regia_agent::server::Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "editor.agent_sessions".into(),
                params: json!({"action":"staged", "session":id, "approve":true}),
            },
            reply,
        })
        .expect("request");
        h.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
        h.app.update();
        let error = answer
            .try_recv()
            .expect("answered")
            .error
            .expect("the group failed");
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("session_staged_failed")
        );
        assert_eq!(scene(h.app.world_mut()), before);
        assert_eq!(undo_depth(h.app.world()), depth);
    }

    /// The headless parity arms (agent_parity_shell) expect a staged decision on an unknown session
    /// to be `session_not_found`, and a malformed decision `session_bad_staged`, before any session.
    #[test]
    fn agent_sessions_staged_decisions_validate_before_running() {
        let mut world = World::new();
        crate::agent_ext::install(&mut world);
        let code = |world: &mut World, params: Value| {
            agent_sessions(world, &params)
                .expect_err("refused")
                .data
                .and_then(|d| d["code"].as_str().map(str::to_owned))
        };
        for approve in [true, false] {
            assert_eq!(
                code(
                    &mut world,
                    json!({"action":"staged", "session":0, "approve":approve})
                )
                .as_deref(),
                Some("session_not_found")
            );
            assert_eq!(
                code(
                    &mut world,
                    json!({"action":"staged", "session":0, "approve":approve, "items":[1]})
                )
                .as_deref(),
                Some("session_not_found")
            );
        }
        assert_eq!(
            code(&mut world, json!({"action":"staged", "session":0})).as_deref(),
            Some("session_bad_staged")
        );
        assert_eq!(
            code(
                &mut world,
                json!({"action":"staged", "session":0, "approve":true, "items":"all"})
            )
            .as_deref(),
            Some("session_bad_staged")
        );
    }

    #[test]
    fn agent_sessions_project_change_stops_old_children() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        h.app
            .world_mut()
            .resource_mut::<crate::agent_ext::EditorProject>()
            .root = None;
        tick(h.app.world_mut());
        let sessions = h.app.world().resource::<AgentSessions>();
        assert!(sessions.sessions[&id].process.is_none());
        assert!(!sessions.tokens.is_live(id));
    }

    #[test]
    fn an_outside_assistant_keeps_its_root_while_no_project_is_open() {
        let (here, other) = (Path::new("/work/here"), Path::new("/work/other"));
        // Its paths resolve against the agent root, with or without an open project.
        assert!(!root_is_gone(here, true, None, Some(here)));
        assert!(!root_is_gone(here, true, Some(here), Some(here)));
        assert!(root_is_gone(here, true, Some(other), Some(other)));
        // A started agent belongs to the open project.
        assert!(!root_is_gone(here, false, Some(here), None));
        assert!(root_is_gone(here, false, None, Some(here)));
        assert!(root_is_gone(here, false, Some(other), None));
    }

    /// The `.staged.json` files under the project's agent session directory.
    fn staged_files(root: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(root.join(".regia/agent_sessions")) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.to_string_lossy().ends_with(".staged.json"))
            .collect();
        files.sort();
        files
    }

    /// Ids of a session snapshot's staged calls, in order.
    fn staged_ids(session: &Value) -> Vec<u64> {
        session["staged"]
            .as_array()
            .map(|staged| staged.iter().filter_map(|s| s["id"].as_u64()).collect())
            .unwrap_or_default()
    }

    /// Answers an `editor.agent_sessions` call that is expected to fail with its error code.
    fn refused_code(h: &mut Harness, params: Value) -> Option<String> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (reply, answer) = crossbeam_channel::bounded(1);
        tx.send(regia_agent::server::Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "editor.agent_sessions".into(),
                params,
            },
            reply,
        })
        .expect("request");
        h.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
        h.app.update();
        answer
            .try_recv()
            .expect("answered")
            .error
            .and_then(|error| error.data)
            .and_then(|data| data["code"].as_str().map(str::to_owned))
    }

    impl Harness {
        /// Drops the session resource the way an editor exit does (every session stops), then
        /// installs a fresh one with new token ids, as the next editor run starts with.
        fn restart_sessions(&mut self) {
            self.app.world_mut().remove_resource::<AgentSessions>();
            let (tx, events) = mpsc::channel();
            self.events = events;
            self.app.insert_resource(AgentSessions {
                sessions: BTreeMap::new(),
                tokens: ToolTokens::default(),
                server: None,
                wake: Some(Arc::new(move || {
                    let _ = tx.send(());
                })),
                held: None,
                restored: None,
            });
        }
    }

    /// AI-01 (KI-ED-112): stopping a Propose session keeps its staged calls for review; the owner
    /// still approves them as one undo entry, and the saved queue is removed once it is empty.
    #[test]
    fn agent_sessions_staged_calls_survive_a_session_stop() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let depth = undo_depth(h.app.world());
        for name in ["Kept first", "Kept second"] {
            let answer = h.child_call(id, "editor.spawn", json!({"name":name}));
            assert!(answer.contains("\"staged\":true"), "{answer}");
        }
        let before = staged_ids(&h.call(json!({"action":"list"}))["sessions"][0]);
        assert_eq!(before.len(), 2);
        let stopped = h.call(json!({"action":"stop", "session":id}));
        assert_eq!(stopped["running"], false, "{stopped}");
        assert_eq!(
            staged_ids(&stopped),
            before,
            "stopping keeps the staged calls: {stopped}"
        );
        assert_eq!(stopped["attention"], true, "{stopped}");
        assert_eq!(
            staged_files(&h.root).len(),
            1,
            "the queue is saved with the session"
        );
        let reply = h.call(json!({"action":"staged", "session":id, "approve":true}));
        assert_eq!(staged_ids(&reply), Vec::<u64>::new(), "{reply}");
        assert_eq!(named(h.app.world_mut(), "Kept first"), 1);
        assert_eq!(named(h.app.world_mut(), "Kept second"), 1);
        assert_eq!(undo_depth(h.app.world()), depth + 1, "one undo entry");
        assert!(
            staged_files(&h.root).is_empty(),
            "a decided queue leaves no saved calls behind"
        );
    }

    /// AI-01 (KI-ED-112): after an editor restart the stopped session comes back with its staged
    /// calls pending under the same ids, so a `staged_ref` still links them. An entity a call names
    /// is found again by its guid (entity ids change between runs), and approval is one undo entry.
    #[test]
    fn agent_sessions_staged_queue_restores_after_a_restart() {
        let mut h = Harness::new();
        let guid = regia_core::id::Guid::from_u128(0xA1_0001);
        let spawn_box = |world: &mut World| {
            world
                .spawn((
                    regia_scene::prelude::Name::new("Restored box"),
                    regia_scene::prelude::Transform::default(),
                    regia_scene::prelude::EntityGuid(guid),
                ))
                .id()
        };
        let old_box = spawn_box(h.app.world_mut());
        let id = h.start(Mode::Propose);
        let parent = h.child_call(id, "editor.spawn", json!({"name":"Restored parent"}));
        let parent: Value = serde_json::from_str(parent.trim_start_matches("reply:")).expect("JSON");
        let moved = h.child_call(
            id,
            "editor.reparent",
            json!({"entities":[old_box.to_bits()], "parent": {"staged_ref": parent["staged_id"]}}),
        );
        assert!(moved.contains("\"staged\":true"), "{moved}");
        let ids = staged_ids(&h.call(json!({"action":"list"}))["sessions"][0]);
        h.restart_sessions();
        // The next run loads the level again: the same guid, a different entity id.
        h.app.world_mut().despawn(old_box);
        let new_box = spawn_box(h.app.world_mut());
        assert_ne!(new_box.to_bits(), old_box.to_bits());
        tick(h.app.world_mut());
        let list = h.call(json!({"action":"list"}));
        let sessions = list["sessions"].as_array().expect("sessions");
        assert_eq!(sessions.len(), 1, "the stopped session is back: {list}");
        let session = &sessions[0];
        assert_eq!(session["running"], false, "{session}");
        assert_eq!(session["restored"], true, "{session}");
        assert_eq!(session["mode"], "propose", "{session}");
        assert_eq!(session["attention"], true, "{session}");
        assert_eq!(staged_ids(session), ids, "same calls, same ids, same order");
        assert!(
            session["messages"].to_string().contains("Staged editor.reparent"),
            "the transcript comes back from the history file: {session}"
        );
        let restored = session["id"].as_u64().expect("session id");
        let depth = undo_depth(h.app.world());
        let reply = h.call(json!({"action":"staged", "session":restored, "approve":true}));
        assert_eq!(staged_ids(&reply), Vec::<u64>::new(), "{reply}");
        let world = h.app.world_mut();
        let mut names = world.query::<(Entity, &regia_scene::prelude::Name)>();
        let parent_entity = names
            .iter(world)
            .find(|(_, name)| name.as_str() == "Restored parent")
            .map(|(entity, _)| entity)
            .expect("parent spawned");
        assert_eq!(
            world.get::<ChildOf>(new_box).map(ChildOf::parent),
            Some(parent_entity),
            "the call moved the entity with the saved guid under the staged parent"
        );
        assert_eq!(undo_depth(world), depth + 1, "one undo entry");
        assert!(staged_files(&h.root).is_empty());
    }

    /// AI-01: a restored call that names an entity no longer in the level fails at approval and
    /// nothing of the approved group is applied.
    #[test]
    fn agent_sessions_a_restored_call_whose_entity_is_gone_applies_nothing() {
        let mut h = Harness::new();
        let gone = h
            .app
            .world_mut()
            .spawn((
                regia_scene::prelude::Transform::default(),
                regia_scene::prelude::EntityGuid(regia_core::id::Guid::from_u128(0xA1_0002)),
            ))
            .id();
        let id = h.start(Mode::Propose);
        h.child_call(id, "editor.spawn", json!({"name":"Never parent"}));
        let moved = h.child_call(id, "editor.reparent", json!({"entities":[gone.to_bits()]}));
        assert!(moved.contains("\"staged\":true"), "{moved}");
        h.restart_sessions();
        h.app.world_mut().despawn(gone);
        tick(h.app.world_mut());
        let list = h.call(json!({"action":"list"}));
        let restored = list["sessions"][0]["id"].as_u64().expect("restored session");
        let before = scene(h.app.world_mut());
        let depth = undo_depth(h.app.world());
        assert_eq!(
            refused_code(
                &mut h,
                json!({"action":"staged", "session":restored, "approve":true})
            )
            .as_deref(),
            Some("session_staged_failed")
        );
        assert_eq!(scene(h.app.world_mut()), before, "nothing was applied");
        assert_eq!(undo_depth(h.app.world()), depth);
        let list = h.call(json!({"action":"list"}));
        assert_eq!(staged_ids(&list["sessions"][0]), Vec::<u64>::new(), "{list}");
        assert!(
            list["sessions"][0]["messages"]
                .to_string()
                .contains("no longer in the level"),
            "{list}"
        );
        assert!(staged_files(&h.root).is_empty());
    }

    /// AI-01: restoring never trusts the saved file: unreadable files restore nothing, and a call
    /// to a method that is no longer stageable is dropped with a transcript line.
    #[test]
    fn agent_sessions_restore_skips_bad_files_and_calls() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        h.child_call(id, "editor.spawn", json!({"name":"Survivor"}));
        h.restart_sessions();
        let files = staged_files(&h.root);
        assert_eq!(files.len(), 1, "{files:?}");
        let mut saved: Value =
            serde_json::from_slice(&std::fs::read(&files[0]).expect("saved queue")).expect("JSON");
        let mut extra = saved["calls"][0].clone();
        extra["id"] = json!(9);
        extra["method"] = json!("editor.undo");
        saved["calls"].as_array_mut().expect("calls").push(extra);
        std::fs::write(&files[0], saved.to_string()).expect("edit saved queue");
        let dir = h.root.join(".regia/agent_sessions");
        std::fs::write(dir.join("broken.staged.json"), b"{not json").expect("broken file");
        std::fs::write(
            dir.join("future.staged.json"),
            json!({"format_version": 99, "calls": []}).to_string(),
        )
        .expect("future file");
        tick(h.app.world_mut());
        let list = h.call(json!({"action":"list"}));
        let sessions = list["sessions"].as_array().expect("sessions");
        assert_eq!(sessions.len(), 1, "only the valid file restores: {list}");
        assert_eq!(staged_ids(&sessions[0]), vec![1], "{list}");
        assert!(
            sessions[0]["messages"]
                .to_string()
                .contains("Dropped staged call 9 (editor.undo)"),
            "{list}"
        );
        // Restoring happens once per project: another tick adds nothing.
        tick(h.app.world_mut());
        let again = h.call(json!({"action":"list"}));
        assert_eq!(again["sessions"].as_array().map(Vec::len), Some(1));
    }

    /// Deciding a subset persists only the remaining calls, so neither approval nor rejection
    /// can replay a decided call when the editor opens the project again.
    #[test]
    fn agent_sessions_partial_decisions_survive_repeated_restarts() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        for name in ["Approved once", "Rejected once", "Still pending"] {
            h.child_call(id, "editor.spawn", json!({"name":name}));
        }
        h.call(json!({"action":"stop", "session":id}));
        h.call(json!({"action":"staged", "session":id, "approve":true, "items":[1]}));
        h.call(json!({"action":"staged", "session":id, "approve":false, "items":[2]}));
        for _ in 0..2 {
            h.restart_sessions();
            tick(h.app.world_mut());
            let list = h.call(json!({"action":"list"}));
            assert_eq!(list["sessions"].as_array().map(Vec::len), Some(1));
            assert_eq!(staged_ids(&list["sessions"][0]), vec![3], "{list}");
            let id = list["sessions"][0]["id"].as_u64().expect("restored id");
            assert!(!h.app.world().resource::<AgentSessions>().tokens.is_live(id));
            assert_eq!(named(h.app.world_mut(), "Approved once"), 1);
            assert_eq!(named(h.app.world_mut(), "Rejected once"), 0);
            assert_eq!(named(h.app.world_mut(), "Still pending"), 0);
        }
        let list = h.call(json!({"action":"list"}));
        h.call(json!({"action":"staged", "session":list["sessions"][0]["id"], "approve":false}));
        h.restart_sessions();
        tick(h.app.world_mut());
        assert_eq!(h.call(json!({"action":"list"}))["sessions"], json!([]));
        assert!(staged_files(&h.root).is_empty());
    }

    /// A project switch refuses approval without consuming the queue; rejection remains possible
    /// and removes its saved file in the original project.
    #[test]
    fn agent_sessions_another_project_can_only_reject_kept_calls() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        h.child_call(id, "editor.spawn", json!({"name":"Wrong project"}));
        h.app
            .world_mut()
            .resource_mut::<crate::agent_ext::EditorProject>()
            .root = None;
        tick(h.app.world_mut());
        assert_eq!(
            refused_code(&mut h, json!({"action":"staged", "session":id, "approve":true})).as_deref(),
            Some("session_staged_other_project")
        );
        let list = h.call(json!({"action":"list"}));
        assert_eq!(staged_ids(&list["sessions"][0]), vec![1]);
        assert_eq!(staged_files(&h.root).len(), 1);
        h.call(json!({"action":"staged", "session":id, "approve":false}));
        assert!(staged_files(&h.root).is_empty());
        assert_eq!(named(h.app.world_mut(), "Wrong project"), 0);
    }

    /// Integer camera coordinates are numeric data, even though their parameter is named
    /// `target`; restoring must not try to resolve them as entity ids.
    #[test]
    fn agent_sessions_restored_camera_target_keeps_its_coordinates() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let staged = h.child_call(
            id,
            "editor.viewport_instance_set",
            json!({"id":17, "create":true, "target":[1, 2, 3]}),
        );
        assert!(staged.contains("\"staged\":true"), "{staged}");
        h.restart_sessions();
        tick(h.app.world_mut());
        let list = h.call(json!({"action":"list"}));
        let id = list["sessions"][0]["id"].as_u64().expect("restored id");
        h.call(json!({"action":"staged", "session":id, "approve":true}));
        let registry = h
            .app
            .world()
            .resource::<crate::viewport_instance::ViewportInstances>();
        let camera = &registry.get(17).expect("created viewport").instance.camera;
        assert_eq!(camera.target, regia_core::math::Vec3::new(1.0, 2.0, 3.0));
    }

    /// A successful transcript write must not hide a queue write failure. Retrying after the
    /// filesystem obstruction is removed saves the pending calls and clears the warning.
    #[test]
    fn agent_sessions_staged_save_failure_stays_visible_after_stop() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let history = h.app.world().resource::<AgentSessions>().sessions[&id]
            .history
            .clone();
        let queue_path = staged_path(&history);
        let mut temporary = queue_path.as_os_str().to_owned();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        std::fs::create_dir(&temporary).expect("obstruct the queue's temporary file");
        let answer = h.child_call(id, "editor.spawn", json!({"name":"Needs durable save"}));
        assert!(answer.contains("\"staged\":true"), "{answer}");
        let stopped = h.call(json!({"action":"stop", "session":id}));
        assert_eq!(
            stopped["history_error"], true,
            "the queue is not saved: {stopped}"
        );
        assert_eq!(staged_ids(&stopped), vec![1]);
        assert!(!queue_path.exists());
        assert!(history.is_file(), "the transcript was saved successfully");

        std::fs::remove_dir(&temporary).expect("remove the obstruction");
        let retried = h.call(json!({"action":"stop", "session":id}));
        assert_eq!(retried["history_error"], false, "{retried}");
        let saved: SavedQueue =
            serde_json::from_slice(&std::fs::read(&queue_path).expect("saved queue")).expect("queue JSON");
        assert_eq!(saved.calls.len(), 1);
        assert_eq!(saved.calls[0].state, "pending");
        h.restart_sessions();
        tick(h.app.world_mut());
        let list = h.call(json!({"action":"list"}));
        assert_eq!(staged_ids(&list["sessions"][0]), vec![1], "{list}");
    }

    /// A private RPC frame can exceed the restore file budget. Refuse such a proposal before
    /// accepting it, rather than writing a queue that the next editor run silently skips.
    /// The text sits inside a list because the dispatcher caps a string parameter itself at 1 MiB.
    #[test]
    fn agent_sessions_oversize_saved_queue_is_refused_before_staging() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        let scope = {
            let sessions = h.app.world().resource::<AgentSessions>();
            sessions
                .tokens
                .lookup(&sessions.sessions[&id].token)
                .expect("live scope")
        };
        let (reply, answer) = crossbeam_channel::bounded(1);
        dispatch_or_stage(
            h.app.world_mut(),
            regia_agent::scope::ScopedInbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: "editor.spawn".into(),
                    params: json!({"name":"Oversize", "notes":[
                        "x".repeat(usize::try_from(MAX_SAVED_BYTES).expect("limit fits usize"))
                    ]}),
                },
                reply,
                scope,
            },
            false,
            false,
        );
        let response = answer.try_recv().expect("answered");
        let code = response
            .error
            .as_ref()
            .and_then(|error| error.data.as_ref())
            .and_then(|data| data["code"].as_str());
        assert_eq!(
            code,
            Some("session_staged_full"),
            "the saved queue must fit its restore budget"
        );
        let list = h.call(json!({"action":"list"}));
        assert!(staged_ids(&list["sessions"][0]).is_empty());
        assert!(staged_files(&h.root).is_empty());
        assert_eq!(
            h.app.world().resource::<AgentSessions>().sessions[&id].next_staged,
            1
        );
    }

    /// A child that never prints a usage line still edits, and the snapshot stays at zero.
    #[test]
    fn agent_sessions_child_without_usage_lines_still_spawns() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        let answer = h.child_call(id, "editor.spawn", json!({"name":"Plain"}));
        assert!(answer.starts_with("reply:"), "{answer}");
        let list = h.call(json!({"action":"list"}));
        let session = &list["sessions"][0];
        assert_eq!(session["usage"]["input_tokens"], 0);
        assert_eq!(session["usage"]["output_tokens"], 0);
        assert_eq!(session["usage"]["cost"], json!([]));
        assert_eq!(session["budget_closed"], false);
        assert_eq!(session["usage_reported"], false);
        assert_eq!(session["id"], id);
    }

    /// Three usage lines sum as decimals, not as binary floats.
    #[test]
    fn agent_sessions_usage_lines_sum_exactly() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        h.send(
            id,
            json!({
                "fixture": "usage_lines",
                "marker": "usage-sum-ready",
                "lines": [
                    {"kind":"usage","input_tokens":5,"output_tokens":1,"cost":{"amount":"0.010","currency":"USD"}},
                    {"kind":"usage","input_tokens":5,"output_tokens":1,"cost":{"amount":"0.020","currency":"usd"}},
                    {"kind":"usage","input_tokens":5,"output_tokens":1,"cost":{"amount":"0.030","currency":"USD"}}
                ]
            }),
        );
        h.wait_for(id, "usage-sum-ready");
        let list = h.call(json!({"action":"list"}));
        let session = &list["sessions"][0];
        assert_eq!(session["usage"]["input_tokens"], 15);
        assert_eq!(session["usage"]["output_tokens"], 3);
        assert_eq!(session["usage"]["cost"][0]["amount"], "0.06");
        assert_eq!(session["usage"]["cost"][0]["currency"], "USD");
        assert_eq!(session["usage_reported"], true);
    }

    /// The gate stays open below the ceiling, closes when the reported cost reaches it,
    /// and Continue lets the next edit through. A read call still answers while it is closed.
    #[test]
    fn agent_sessions_budget_closes_spawn_at_the_limit_and_continue_reopens() {
        let mut h = Harness::new();
        h.app
            .world_mut()
            .resource_mut::<EditorPreferences>()
            .set(
                "agents.session_budget",
                &PrefValue::Text(r#"{"USD":"0.050"}"#.to_string()),
            )
            .expect("budget pref");
        let id = h.start(Mode::Act);
        h.send(
            id,
            json!({
                "fixture": "usage_lines",
                "marker": "under-budget",
                "lines": [
                    {"kind":"usage","cost":{"amount":"0.010","currency":"USD"}},
                    {"kind":"usage","cost":{"amount":"0.020","currency":"USD"}}
                ]
            }),
        );
        h.wait_for(id, "under-budget");
        let under = h.child_call(id, "editor.spawn", json!({"name":"Under"}));
        assert!(under.starts_with("reply:"), "{under}");
        h.send(
            id,
            json!({
                "fixture": "usage_lines",
                "marker": "at-budget",
                "lines": [
                    {"kind":"usage","cost":{"amount":"0.020","currency":"USD"}}
                ]
            }),
        );
        h.wait_for(id, "at-budget");
        let closed = h.child_call(id, "editor.spawn", json!({"name":"Closed"}));
        assert!(closed.contains("session_budget_reached"), "{closed}");
        let list = h.call(json!({"action":"list"}));
        assert_eq!(list["sessions"][0]["budget_closed"], true);
        let read = h.child_call(id, "editor.history", json!({}));
        assert!(read.starts_with("reply:"), "{read}");
        h.call(json!({"action":"continue_budget", "session": id}));
        let reopened = h.child_call(id, "editor.spawn", json!({"name":"Reopened"}));
        assert!(reopened.starts_with("reply:"), "{reopened}");
    }

    /// A recognized usage line with a bad field stops the session and drops later lines.
    #[test]
    fn agent_sessions_malformed_usage_stops_the_session() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        h.send(id, json!({"fixture":"bad_usage"}));
        loop {
            tick(h.app.world_mut());
            let sessions = h.app.world().resource::<AgentSessions>();
            let session = &sessions.sessions[&id];
            if session.process.is_none() {
                let text = session
                    .messages
                    .iter()
                    .map(|message| message.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(text.contains("session_bad_usage"), "{text}");
                assert!(!text.contains("should-not-arrive"), "{text}");
                break;
            }
            assert!(
                h.events.recv_timeout(HANG_GUARD).is_ok(),
                "child or socket wake (hang guard) while waiting for the usage fault"
            );
        }
    }
    #[test]
    fn assist_forces_staged_review() {
        let mut h = Harness::new();
        std::fs::write(h.root.join("Regia.toml"), "[agent]\nseat = \"assist\"\n").expect("manifest");
        let id = h.start(Mode::Act);
        let before = scene(h.app.world_mut()).entities.len();
        let reply = h.child_call(id, "editor.spawn", json!({"name":"Proposal"}));
        assert!(reply.contains("\"staged\":true"), "{reply}");
        assert_eq!(scene(h.app.world_mut()).entities.len(), before);
        let changes =
            regia_agent::call_local(h.app.world_mut(), "editor.agent_changes_state", json!({}), None);
        assert!(format!("{changes:?}").contains("editor.spawn"), "{changes:?}");
    }

    #[test]
    fn assist_permission_table_play_runs_directly() {
        let method = MethodSchema {
            name: "play.step",
            tool: "play_step",
            description: "Step play.",
            params: &[],
            result: "step",
            permission: Permission::Play,
            mutating: true,
        };
        assert!(guard(Mode::Propose, false, false, &method).is_ok());
    }
}
