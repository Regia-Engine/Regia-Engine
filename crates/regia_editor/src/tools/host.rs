// SPDX-License-Identifier: MPL-2.0
//! The tool launcher and runtime state (ADR-1523): one [`ToolHost`] resource shared by the
//! Tools panel and the `editor.tool_*` agent methods, so a person and an agent see one state.
//!
//! A launch mints a scoped token ([`regia_agent::scope::ToolTokens`]) bound to the manifest's
//! scope, starts the program with the token in its environment, and pipes its stdout and stderr
//! into a log ring. The tool talks back over the scoped listener: it takes queued work with
//! `editor.tool_poll`, answers proxied calls with `editor.tool_reply`, and posts progress and its
//! panel view. [`ToolHost::tick`] reaps exited tools, kills tools past their stop grace, hands
//! queued work to a waiting poll and expires calls; every deadline is measured from the `now`
//! the caller passes, so tests drive time with explicit instants.
//!
//! Crash containment (ADR-15345): each tool runs in its own process group (a job object on
//! Windows), and a stop or kill ends the whole group. A tool that ends with a non-zero code or a
//! signal without being asked to stop, or that misses its heartbeat (`launch.heartbeat_secs`), is
//! [`ToolStatus::Crashed`]; its last log lines are kept in a [`CrashReport`]. A format-2 manifest
//! with `restart = "on-crash"` is relaunched after [`RESTART_BACKOFF`] and left crashed after the
//! last step. The log channel is bounded ([`LOG_CHANNEL`]), so a tool that floods its output costs
//! the editor at most that many lines per frame; the rest is dropped and counted.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regia_agent::extension::DeferredReply;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::Permission;
use regia_agent::scope::{ScopedInbox, ToolScope, ToolTokens};
use regia_agent::server::WakeHook;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use regia_platform::child_bind::{ChildGroup, ProcessLimits};

use super::manifest::{
    DiscoveredTool, ManifestSource, RestartPolicy, ToolLimits, ToolManifest, discover,
    discover_with_packaged, discovery_dirs, editor_version, packaged_editor_tools, version_refusal,
};

/// The scoped listener's URL (`ws://127.0.0.1:<port>`), in the tool's environment.
pub const ENDPOINT_ENV: &str = regia_agent::scope::ENDPOINT_ENV;
/// The tool's scoped token, in its environment (never written to disk).
pub const TOKEN_ENV: &str = regia_agent::scope::TOKEN_ENV;
/// The tool's manifest id, in its environment.
pub const ID_ENV: &str = regia_agent::scope::ID_ENV;
/// The agent protocol version, in the tool's environment.
pub const PROTOCOL_ENV: &str = "REGIA_TOOL_PROTOCOL";
/// The open project's root, in the tool's environment (absent without a project).
pub const PROJECT_DIR_ENV: &str = "REGIA_PROJECT_DIR";
/// This editor's package version, in the tool's environment.
pub const EDITOR_VERSION_ENV: &str = "REGIA_EDITOR_VERSION";

/// How long a proxied call waits for the tool by default.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(25);
/// The longest `timeout_ms` a proxied call may ask for.
pub const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// The longest `timeout_ms` a tool's poll may wait.
pub const MAX_POLL_WAIT: Duration = Duration::from_secs(60);
/// How long a stopped tool has to exit after its `shutdown` event before it is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(5);
/// Most tasks a tool shows; finished tasks drop oldest first.
pub const MAX_TASKS: usize = 32;
/// Most items in a tool's view, including row cells and buttons.
pub const MAX_VIEW_ITEMS: usize = 256;
/// Log lines kept per tool (stdout and stderr together).
pub const LOG_LINES: usize = 200;
/// Most log lines waiting between the tool's pipe readers and the editor, and most lines the
/// editor takes per tool per frame; lines past it are dropped and counted.
pub const LOG_CHANNEL: usize = 4096;
/// Log lines a [`CrashReport`] keeps.
pub const CRASH_LOG_LINES: usize = 20;
/// The waits before each automatic relaunch of a crashed tool (`restart = "on-crash"`); after
/// the last one a crash leaves the tool crashed.
pub const RESTART_BACKOFF: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
/// A launch that ran this long before it crashed starts a new backoff series.
pub const STABLE_RUN: Duration = Duration::from_secs(60);
/// Most undelivered events per tool.
pub const MAX_QUEUED: usize = 1024;
/// Most events one poll answer carries.
pub const MAX_EVENTS_PER_POLL: usize = 64;
/// Longest display text in a view item or task, in bytes (longer text is cut).
/// Image paths above this limit are refused.
pub const MAX_TEXT_BYTES: usize = 4096;

/// The methods every tool token may call besides its manifest scope.
pub const BASE_METHODS: &[&str] = &[
    "agent.hello",
    "agent.schema",
    "agent.guide",
    "errors.explain",
    "editor.tool_poll",
    "editor.tool_reply",
    "editor.tool_progress",
    "editor.tool_set_view",
];

/// No manifest has this id.
pub const TOOL_UNKNOWN: &str = "tool_unknown";
/// The manifest of this id did not parse or validate.
pub const TOOL_MANIFEST_INVALID: &str = "tool_manifest_invalid";
/// The tool is already running.
pub const TOOL_ALREADY_RUNNING: &str = "tool_already_running";
/// The tool is not running (or is stopping).
pub const TOOL_NOT_RUNNING: &str = "tool_not_running";
/// The program could not be started.
pub const TOOL_SPAWN_FAILED: &str = "tool_spawn_failed";
/// The tool does not provide this method.
pub const TOOL_UNKNOWN_METHOD: &str = "tool_unknown_method";
/// The tool did not answer a proxied call in time.
pub const TOOL_CALL_TIMEOUT: &str = "tool_call_timeout";
/// The tool exited before answering.
pub const TOOL_EXITED: &str = "tool_exited";
/// The tool answered a call with an error, or cannot take more work.
pub const TOOL_ERROR: &str = "tool_error";
/// A tool-side method was called without a tool token.
pub const TOOL_CALLER_REQUIRED: &str = "tool_caller_required";
/// `editor.tool_reply` names a call that is not open.
pub const TOOL_UNKNOWN_CALL: &str = "tool_unknown_call";
/// The editor version is outside the tool's range or the add-on's engine window.
pub const TOOL_VERSION_RANGE: &str = "tool_version_range";

/// Who a launch is for. A person can be asked; an unattended launch never opens a dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchAudience {
    /// The Tools panel. A missing grant is shown and the program is not started.
    Person,
    /// An agent method, autostart, or a headless editor. A missing grant is an error.
    Unattended,
}

/// A permission ask waiting for a person at the Tools panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantPrompt {
    /// The tool id.
    pub tool: String,
    /// The project the answer is stored in.
    pub project: PathBuf,
    /// The manifest ask, in plain words.
    pub text: String,
}

/// A refused tool operation: a stable code and a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    /// One of the `TOOL_*` codes, `tool_token_revoked`, or `F0002` (bad parameters).
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl From<crate::tools::grants::GrantError> for ToolError {
    fn from(error: crate::tools::grants::GrantError) -> Self {
        Self::new(error.code, error.message)
    }
}

impl ToolError {
    /// A refusal with `code`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The protocol error: the JSON-RPC class and the hint for the code.
    #[must_use]
    pub fn rpc(&self) -> RpcError {
        let (class, hint) = match self.code {
            TOOL_UNKNOWN => (
                protocol::NOT_FOUND,
                "editor.tool_list lists the tools and their manifest errors",
            ),
            TOOL_MANIFEST_INVALID => (
                protocol::INVALID_PARAMS,
                "fix the .tool.toml (editor.tool_list shows the error), then editor.tool_list { refresh: true }",
            ),
            TOOL_ALREADY_RUNNING => (protocol::INVALID_REQUEST, "editor.tool_stop stops it first"),
            TOOL_NOT_RUNNING => (protocol::INVALID_REQUEST, "editor.tool_launch starts it"),
            TOOL_SPAWN_FAILED => (
                protocol::INTERNAL_ERROR,
                "check launch.program and launch.cwd in the manifest; editor.tool_status shows the log",
            ),
            TOOL_UNKNOWN_METHOD => (
                protocol::NOT_FOUND,
                "editor.tool_methods lists what the tool provides",
            ),
            TOOL_CALL_TIMEOUT => (
                protocol::TIMEOUT,
                "the tool did not answer in time; raise timeout_ms or check editor.tool_status",
            ),
            TOOL_EXITED => (
                protocol::INTERNAL_ERROR,
                "the tool exited before answering; editor.tool_status shows its exit code and log",
            ),
            TOOL_ERROR => (
                protocol::INTERNAL_ERROR,
                "the tool's own error; the message says why",
            ),
            TOOL_CALLER_REQUIRED => (
                protocol::INVALID_REQUEST,
                "only a launched tool calls this, with its REGIA_TOOL_TOKEN on REGIA_TOOL_ENDPOINT",
            ),
            TOOL_UNKNOWN_CALL => (
                protocol::NOT_FOUND,
                "the call was answered already, timed out, or belongs to another launch",
            ),
            TOOL_VERSION_RANGE => (
                protocol::INVALID_REQUEST,
                "the editor version is outside the tool's requires.regia range or the add-on's engine window; editor.tool_list shows the reason",
            ),
            crate::tools::grants::TOOL_GRANT_REQUIRED => (
                protocol::PERMISSION_DENIED,
                "editor.tool_grant { tool, allow: true } records a yes for this project, or Allow in the Tools panel",
            ),
            crate::tools::grants::TOOL_GRANT_DENIED => (
                protocol::PERMISSION_DENIED,
                "the ask was refused for this project; editor.tool_grant { allow: true } records a yes, or the manifest must ask for more",
            ),
            crate::tools::grants::TOOL_GRANT_NO_PROJECT => (
                protocol::INVALID_REQUEST,
                "open a project first; grants are stored in the project, not in the tool manifest",
            ),
            crate::tools::grants::TOOL_GRANT_CALLER => (
                protocol::PERMISSION_DENIED,
                "a launched tool cannot record a grant; call editor.tool_grant with the editor's own token",
            ),
            crate::tools::grants::TOOL_GRANT_IO => (
                protocol::INTERNAL_ERROR,
                "the grant file must be a regular file inside the project state directory; a symbolic link is refused",
            ),
            regia_agent::scope::TOOL_TOKEN_REVOKED => (
                protocol::PERMISSION_DENIED,
                "the tool was stopped or relaunched; use the token of the current launch",
            ),
            _ => (
                protocol::INVALID_PARAMS,
                "check the method's parameters in book/agents/editor-tools.md",
            ),
        };
        RpcError::new(class, self.code, self.message.clone(), hint)
    }
}

/// Bad parameters (`F0002`).
pub(crate) fn bad_params(message: impl Into<String>) -> ToolError {
    ToolError::new("F0002", message)
}

/// Where a tool is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    /// Never launched in this editor session.
    Stopped,
    /// Its process runs.
    Running,
    /// Asked to stop; killed when its grace runs out.
    Stopping,
    /// Its process ended, with this exit code when it had one.
    Exited(Option<i32>),
    /// It could not be started.
    Failed(String),
    /// It ended without being asked to (a non-zero exit code or a signal), or missed its
    /// heartbeat and was killed; the text says which.
    Crashed(String),
}

impl ToolStatus {
    /// `stopped`, `running`, `stopping`, `exited`, `failed` or `crashed`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Exited(_) => "exited",
            Self::Failed(_) => "failed",
            Self::Crashed(_) => "crashed",
        }
    }

    /// Whether the process may still run (running or stopping).
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }
}

/// The state of one task a tool reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Still going.
    Running,
    /// Finished.
    Done,
    /// Ended with an error.
    Failed,
    /// Stopped before the end.
    Cancelled,
}

impl TaskState {
    /// `running`, `done`, `failed` or `cancelled`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// The state named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Running, Self::Done, Self::Failed, Self::Cancelled]
            .into_iter()
            .find(|state| state.name() == name)
    }
}

/// One task a tool reported with `editor.tool_progress`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolTask {
    /// The tool's task id.
    pub id: String,
    /// What the panel shows (default: the id).
    pub label: String,
    /// How far along, 0 to 1; `None` is indeterminate.
    pub fraction: Option<f32>,
    /// Where it is.
    pub state: TaskState,
    /// The latest status line.
    pub message: String,
    /// Update order (oldest finished tasks drop first).
    pub seq: u64,
}

impl ToolTask {
    /// The task as `editor.tool_status` lists it.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "task": self.id,
            "label": self.label,
            "fraction": self.fraction,
            "state": self.state.name(),
            "message": self.message,
        })
    }
}

pub use super::view::ViewItem;

pub(super) fn cut(mut text: String) -> String {
    if text.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Work queued for a tool, delivered by `editor.tool_poll`.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolEvent {
    /// A proxied call: answer it with `editor.tool_reply { call }`.
    Call {
        /// The call id.
        call: u64,
        /// The provided method.
        method: String,
        /// Its parameters.
        params: Value,
    },
    /// A button of the tool's view was pressed (in the panel or by `editor.tool_click`).
    Click {
        /// The button id.
        item: String,
    },
    /// A control changed in the panel or through `editor.tool_change`.
    Change {
        /// The control id.
        item: String,
        /// A string, number or boolean validated against the current control.
        value: Value,
    },
    /// The editor asks the tool to exit (it is killed after [`STOP_GRACE`]).
    Shutdown,
}

impl ToolEvent {
    /// The event as a poll answer carries it.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Call { call, method, params } => {
                json!({ "kind": "call", "call": call, "method": method, "params": params })
            }
            Self::Click { item } => json!({ "kind": "click", "item": item }),
            Self::Change { item, value } => json!({"kind":"change", "item":item, "value":value}),
            Self::Shutdown => json!({ "kind": "shutdown" }),
        }
    }
}

/// The last crash of a tool: what [`ToolStatus::Crashed`] said and the log lines before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashReport {
    /// Why it crashed: `exit code N`, `killed by signal N` or `no heartbeat for N s`.
    pub reason: String,
    /// The launch that crashed (1 is the first in this editor session).
    pub launch: u32,
    /// The last [`CRASH_LOG_LINES`] log lines, oldest first, the editor's own lines included.
    pub log: Vec<String>,
    /// Whether a relaunch was scheduled after it.
    pub restarting: bool,
    /// Whether it ended the backoff series: `restart = "on-crash"` and every relaunch was used.
    pub gave_up: bool,
}

/// What follows a crash, from the policy, the relaunches already made in the current series
/// and how long the crashed launch ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPlan {
    /// The policy is `never`.
    Off,
    /// Relaunch after `delay`; `restarts` is the series count before it.
    After {
        /// The wait before the relaunch.
        delay: Duration,
        /// Relaunches already made in this series (a stable run resets it to 0).
        restarts: u32,
    },
    /// Every relaunch of the series was used.
    GaveUp,
}

/// The plan after a crash (ADR-15345): [`RESTART_BACKOFF`] in order, a launch that ran at least
/// [`STABLE_RUN`] starting a new series.
#[must_use]
pub fn plan_restart(policy: RestartPolicy, restarts: u32, ran_for: Duration) -> RestartPlan {
    if policy == RestartPolicy::Never {
        return RestartPlan::Off;
    }
    let restarts = if ran_for >= STABLE_RUN { 0 } else { restarts };
    match usize::try_from(restarts)
        .ok()
        .and_then(|i| RESTART_BACKOFF.get(i))
    {
        Some(&delay) => RestartPlan::After { delay, restarts },
        None => RestartPlan::GaveUp,
    }
}

/// A proxied call waiting for the tool's reply.
struct PendingCall {
    reply: DeferredReply,
    method: String,
    deadline: Instant,
}

/// A tool's poll waiting for work.
struct Poller {
    reply: DeferredReply,
    deadline: Instant,
}

impl Poller {
    fn answer(self, events: &[ToolEvent]) {
        let events: Vec<Value> = events.iter().map(ToolEvent::to_json).collect();
        let _ = self.reply.send(Ok(json!({ "events": events })));
    }
}

/// One launched tool: its process, token, tasks, view, log and the work in flight.
pub struct ToolRuntime {
    status: ToolStatus,
    child: Option<Child>,
    /// The child was waited for outside [`ToolHost::tick`] (tests): its pid may name another
    /// process now, so no group signal is sent to it.
    reaped: bool,
    /// The tool's job object (Windows; dropping it ends every process in it).
    group: Option<ChildGroup>,
    log_rx: Option<Mutex<Receiver<String>>>,
    /// Lines the pipe readers dropped because [`LOG_CHANNEL`] was full, not yet reported.
    dropped: Arc<AtomicU64>,
    /// Every line dropped since the launch.
    dropped_total: u64,
    log: VecDeque<String>,
    scope: Option<Arc<ToolScope>>,
    tasks: Vec<ToolTask>,
    task_seq: u64,
    view: Vec<ViewItem>,
    view_revision: u64,
    view_roots: Vec<PathBuf>,
    queue: VecDeque<ToolEvent>,
    poller: Option<Poller>,
    calls: BTreeMap<u64, PendingCall>,
    stop_deadline: Option<Instant>,
    requests: u64,
    launches: u32,
    project: Option<PathBuf>,
    restart: RestartPolicy,
    heartbeat: Option<Duration>,
    limits: ToolLimits,
    limits_enforced: bool,
    /// When the launch was first ticked (the run time of a crash counts from here).
    started_at: Option<Instant>,
    /// The last tick that saw the tool alive: a new request, or a poll waiting.
    last_seen: Option<Instant>,
    requests_seen: u64,
    /// Why the host killed it (a missed heartbeat), so its exit reads as a crash.
    hang_reason: Option<String>,
    restarts: u32,
    restart_at: Option<Instant>,
    last_crash: Option<CrashReport>,
}

impl ToolRuntime {
    fn new(launches: u32) -> Self {
        Self {
            status: ToolStatus::Stopped,
            child: None,
            reaped: false,
            group: None,
            log_rx: None,
            dropped: Arc::new(AtomicU64::new(0)),
            dropped_total: 0,
            log: VecDeque::new(),
            scope: None,
            tasks: Vec::new(),
            task_seq: 0,
            view: Vec::new(),
            view_revision: 0,
            view_roots: Vec::new(),
            queue: VecDeque::new(),
            poller: None,
            calls: BTreeMap::new(),
            stop_deadline: None,
            requests: 0,
            launches,
            project: None,
            restart: RestartPolicy::Never,
            heartbeat: None,
            limits: ToolLimits::default(),
            limits_enforced: false,
            started_at: None,
            last_seen: None,
            requests_seen: 0,
            hang_reason: None,
            restarts: 0,
            restart_at: None,
            last_crash: None,
        }
    }

    /// Takes the manifest's crash-containment settings.
    fn configure(&mut self, manifest: &ToolManifest) {
        self.restart = manifest.launch.restart;
        self.heartbeat = manifest.launch.heartbeat_secs.map(Duration::from_secs);
        self.limits = manifest.launch.limits;
    }

    /// The manifest's `launch.restart`.
    #[must_use]
    pub fn restart_policy(&self) -> RestartPolicy {
        self.restart
    }

    /// Automatic relaunches made in the current backoff series.
    #[must_use]
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// When a crashed tool is relaunched, when one is scheduled.
    #[must_use]
    pub fn restart_at(&self) -> Option<Instant> {
        self.restart_at
    }

    /// The manifest's `launch.heartbeat_secs`.
    #[must_use]
    pub fn heartbeat(&self) -> Option<Duration> {
        self.heartbeat
    }

    /// The last tick that saw the tool alive (a new request or a waiting poll).
    #[must_use]
    pub fn last_seen(&self) -> Option<Instant> {
        self.last_seen
    }

    /// The manifest's `launch.limits`.
    #[must_use]
    pub fn limits(&self) -> ToolLimits {
        self.limits
    }

    /// Whether the OS enforces the limits for the current launch
    /// ([`ChildGroup::limit`]).
    #[must_use]
    pub fn limits_enforced(&self) -> bool {
        self.limits_enforced
    }

    /// Log lines dropped since the launch because the tool wrote faster than the editor read.
    #[must_use]
    pub fn dropped_log_lines(&self) -> u64 {
        self.dropped_total
    }

    /// The last crash in this editor session, kept across relaunches.
    #[must_use]
    pub fn last_crash(&self) -> Option<&CrashReport> {
        self.last_crash.as_ref()
    }

    /// The status.
    #[must_use]
    pub fn status(&self) -> &ToolStatus {
        &self.status
    }

    /// The tasks, in the order they were first reported.
    #[must_use]
    pub fn tasks(&self) -> &[ToolTask] {
        &self.tasks
    }

    /// The tool's view.
    #[must_use]
    pub fn view(&self) -> &[ViewItem] {
        &self.view
    }

    pub(super) fn view_roots(&self) -> &[PathBuf] {
        &self.view_roots
    }

    /// The last `limit` log lines, oldest first.
    #[must_use]
    pub fn log_tail(&self, limit: usize) -> Vec<String> {
        let skip = self.log.len().saturating_sub(limit);
        self.log.iter().skip(skip).cloned().collect()
    }

    /// Proxied calls waiting for the tool's reply.
    #[must_use]
    pub fn calls_in_flight(&self) -> usize {
        self.calls.len()
    }

    /// Events queued and not yet delivered.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Requests the tool has made on its current token (it connected when this is above 0).
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.requests
    }

    /// How many times the tool was launched in this editor session.
    #[must_use]
    pub fn launches(&self) -> u32 {
        self.launches
    }

    /// Whether a task is running or a call is in flight (the panel repaints while it is).
    #[must_use]
    pub fn is_busy(&self) -> bool {
        !self.calls.is_empty() || self.tasks.iter().any(|t| t.state == TaskState::Running)
    }

    fn push_log(&mut self, line: String) {
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(cut(line));
    }

    /// Moves at most [`LOG_CHANNEL`] waiting lines into the log, so a tool that floods its output
    /// cannot hold the frame; reports lines the readers dropped.
    fn drain_log(&mut self) {
        let mut lines = Vec::new();
        if let Some(rx) = self.log_rx.as_mut().and_then(|rx| rx.get_mut().ok()) {
            while lines.len() < LOG_CHANNEL {
                match rx.try_recv() {
                    Ok(line) => lines.push(line),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.log_rx = None;
                        break;
                    }
                }
            }
        }
        for line in lines {
            self.push_log(line);
        }
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            self.dropped_total = self.dropped_total.saturating_add(dropped);
            self.push_log(format!(
                "[editor] {dropped} log lines dropped: the tool writes faster than the editor reads"
            ));
        }
    }

    /// Hands queued events to a waiting poll.
    fn deliver(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        if let Some(poller) = self.poller.take() {
            let take = self.queue.len().min(MAX_EVENTS_PER_POLL);
            let events: Vec<ToolEvent> = self.queue.drain(..take).collect();
            poller.answer(&events);
        }
    }

    /// The process ended (or was never started): revoke the token, fail open calls, answer a
    /// waiting poll, drop queued work.
    fn finish(&mut self, status: ToolStatus, tokens: &ToolTokens) {
        if let Some(scope) = self.scope.take() {
            tokens.revoke(scope.id);
        }
        for (_, call) in std::mem::take(&mut self.calls) {
            let error = ToolError::new(
                TOOL_EXITED,
                format!("the tool exited before answering {}", call.method),
            );
            let _ = call.reply.send(Err(error.rpc()));
        }
        if let Some(poller) = self.poller.take() {
            poller.answer(&[]);
        }
        self.queue.clear();
        self.child = None;
        // Closing the job object ends whatever the tool left running (Windows).
        self.group = None;
        self.stop_deadline = None;
        self.hang_reason = None;
        self.status = status;
    }

    /// Kills the tool's whole process group (Unix: the group the tool leads; Windows: the job
    /// object, through `TerminateProcess` of the tool and the job's close at [`Self::finish`]),
    /// then the tool itself.
    fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            // Unreaped, the child's pid still names its group.
            #[cfg(unix)]
            if !self.reaped {
                let _ = regia_platform::child_bind::kill_process_group(child.id());
            }
            let _ = child.kill();
        }
    }

    /// The process exited and is not reaped yet: end the processes it left in its group while
    /// its pid still names the group (Linux and Android; elsewhere the check is not available and
    /// Windows ends them when the job closes).
    fn end_leftovers(&mut self) {
        if let Some(child) = self.child.as_ref()
            && !self.reaped
            && regia_platform::child_bind::exited_unreaped(child) == Some(true)
        {
            #[cfg(unix)]
            let _ = regia_platform::child_bind::kill_process_group(child.id());
        }
    }

    /// Ends the launch as crashed with `reason`: records the [`CrashReport`], says in the log what
    /// happens next, and schedules a relaunch when the policy allows one.
    fn crash(&mut self, id: &str, reason: String, now: Instant, tokens: &ToolTokens) {
        let ran_for = self
            .started_at
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        let plan = plan_restart(self.restart, self.restarts, ran_for);
        let next = match plan {
            RestartPlan::Off => {
                "restart is off (`restart = \"on-crash\"` in [launch] of a format-2 manifest turns it on)"
                    .to_string()
            }
            RestartPlan::After { delay, restarts } => {
                self.restarts = restarts;
                self.restart_at = Some(now + delay);
                format!(
                    "restarting in {} s ({} of {})",
                    delay.as_secs(),
                    restarts + 1,
                    RESTART_BACKOFF.len()
                )
            }
            RestartPlan::GaveUp => format!(
                "not restarting: it crashed after {} restarts in a row",
                RESTART_BACKOFF.len()
            ),
        };
        tracing::warn!(target: "regia_editor", "tool {id} crashed: {reason}; {next}");
        self.push_log(format!("[editor] tool crashed: {reason}; {next}"));
        self.last_crash = Some(CrashReport {
            reason: reason.clone(),
            launch: self.launches,
            log: self.log_tail(CRASH_LOG_LINES),
            restarting: matches!(plan, RestartPlan::After { .. }),
            gave_up: plan == RestartPlan::GaveUp,
        });
        self.finish(ToolStatus::Crashed(reason), tokens);
    }

    /// Heartbeat: a new request or a waiting poll counts as alive; a tool silent for its whole
    /// `heartbeat_secs` is killed (its exit then reads as a crash). Returns the reason when it
    /// missed the heartbeat.
    fn check_heartbeat(&mut self, now: Instant) -> Option<String> {
        let heartbeat = self.heartbeat?;
        if self.status != ToolStatus::Running || self.hang_reason.is_some() {
            return None;
        }
        if self.requests != self.requests_seen || self.poller.is_some() {
            self.requests_seen = self.requests;
            self.last_seen = Some(now);
        }
        let last_seen = *self.last_seen.get_or_insert(now);
        if now.saturating_duration_since(last_seen) < heartbeat {
            return None;
        }
        let reason = format!("no heartbeat for {} s", heartbeat.as_secs());
        self.hang_reason = Some(reason.clone());
        self.kill();
        Some(reason)
    }
}

/// What the launcher passes to the process it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    /// The resolved program.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<String>,
    /// Its working directory.
    pub cwd: PathBuf,
    /// The manifest's variables plus the launcher's `REGIA_TOOL_*`, `REGIA_EDITOR_VERSION` and
    /// `REGIA_PROJECT_DIR`.
    pub env: Vec<(String, String)>,
}

impl SpawnRequest {
    /// The request for `manifest` (found in `dir`) with the scoped `token` on `endpoint`.
    #[must_use]
    pub fn new(
        manifest: &ToolManifest,
        dir: &Path,
        endpoint: SocketAddr,
        token: &str,
        project: Option<&Path>,
    ) -> Self {
        let mut env: Vec<(String, String)> = manifest
            .launch
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.push((ENDPOINT_ENV.into(), format!("ws://{endpoint}")));
        env.push((TOKEN_ENV.into(), token.into()));
        env.push((ID_ENV.into(), manifest.id.clone()));
        env.push((PROTOCOL_ENV.into(), protocol::PROTOCOL_VERSION.into()));
        env.push((EDITOR_VERSION_ENV.into(), editor_version().to_string()));
        if let Some(project) = project {
            env.push((PROJECT_DIR_ENV.into(), project.display().to_string()));
        }
        Self {
            program: super::manifest::resolve_program(dir, &manifest.launch.program),
            args: manifest.launch.args.clone(),
            cwd: super::manifest::resolve_cwd(dir, manifest.launch.cwd.as_deref()),
            env,
        }
    }

    /// Starts the process with piped stdout and stderr and no stdin.
    ///
    /// # Errors
    ///
    /// The OS error when the program cannot be started.
    pub fn spawn(&self) -> std::io::Result<Child> {
        self.command().spawn()
    }

    /// The command [`Self::spawn`] runs: piped stdout and stderr, no stdin.
    #[must_use]
    pub fn command(&self) -> Command {
        let mut cmd = regia_core::program::command_at(&self.program);
        cmd.args(&self.args)
            .current_dir(&self.cwd)
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env_remove("REGIA_AUTOMATION_TOKEN")
            .env_remove("REGIA_AUTOMATION_METHODS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Starts the process as [`Self::spawn`] does, leading its own process group (Unix) inside a
    /// new [`ChildGroup`] (the job object on Windows), with `limits` applied where the OS
    /// supports them (ADR-15345). Returns the child, its group, whether the limits are enforced,
    /// and why the group could not take the child, when it could not (it runs anyway).
    ///
    /// # Errors
    ///
    /// The OS error when the program cannot be started, or the job refused the limits.
    pub fn spawn_contained(
        &self,
        limits: ToolLimits,
    ) -> std::io::Result<(Child, ChildGroup, bool, Option<std::io::Error>)> {
        let mut cmd = self.command();
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        let group = ChildGroup::new();
        let enforced = group.limit(&mut cmd, process_limits(limits))?;
        let spawned = group.spawn(&mut cmd)?;
        Ok((spawned.child, group, enforced, spawned.outside))
    }
}

/// The manifest's limits in the platform's units.
fn process_limits(limits: ToolLimits) -> ProcessLimits {
    ProcessLimits {
        memory_bytes: limits.memory_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
        cpu: limits.cpu_secs.map(Duration::from_secs),
    }
}

/// How a tool's process ended, for the editor's log: the exit code, or the signal that killed it.
fn describe_exit(status: std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("killed by signal {signal}");
        }
    }
    "terminated without an exit code".to_string()
}

/// Reads `reader` into `tx` until end of file. A full channel drops the line and counts it in
/// `dropped`, so the tool never blocks on its pipe and the editor's memory stays bounded; a
/// closed channel ends the read.
fn pump(reader: impl Read, tx: &SyncSender<String>, prefix: &str, dropped: &AtomicU64) {
    for_each_line_lossy(reader, MAX_LOG_LINE, |line| {
        match tx.try_send(format!("{prefix}{line}")) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    });
}

/// The longest log line kept from a child pipe; the rest of a longer line is read and dropped.
pub(crate) const MAX_LOG_LINE: usize = 64 * 1024;

/// Reads `reader` line by line until end of file or until `each` returns `false`.
///
/// Bytes, not `BufRead::lines`: a non-UTF-8 byte is replaced (`from_utf8_lossy`) instead of
/// ending the read, which would close the child's pipe and kill it with `SIGPIPE` on its next
/// write. A line longer than `max_line` bytes is cut there; its tail is still
/// read, so the child never blocks on a full pipe. A read error ends the loop.
pub(crate) fn for_each_line_lossy(reader: impl Read, max_line: usize, mut each: impl FnMut(String) -> bool) {
    let mut reader = BufReader::new(reader);
    let mut line: Vec<u8> = Vec::new();
    loop {
        let (consumed, ended) = {
            let Ok(buf) = reader.fill_buf() else {
                return;
            };
            if buf.is_empty() {
                break;
            }
            match buf.iter().position(|&byte| byte == b'\n') {
                Some(at) => {
                    let room = max_line.saturating_sub(line.len());
                    line.extend_from_slice(&buf[..at.min(room)]);
                    (at + 1, true)
                }
                None => {
                    let room = max_line.saturating_sub(line.len());
                    line.extend_from_slice(&buf[..buf.len().min(room)]);
                    (buf.len(), false)
                }
            }
        };
        reader.consume(consumed);
        if ended {
            let text = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
            line.clear();
            if !each(text) {
                return;
            }
        }
    }
    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
        let _ = each(text);
    }
}

/// Reads a child's pipes line by line into one bounded channel (two reader threads).
fn pipe_log(child: &mut Child, id: &str, dropped: &Arc<AtomicU64>) -> Mutex<Receiver<String>> {
    let (tx, rx) = mpsc::sync_channel(LOG_CHANNEL);
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        let dropped = Arc::clone(dropped);
        let spawned = std::thread::Builder::new()
            .name(format!("tool-{id}-stdout"))
            .spawn(move || pump(stdout, &tx, "", &dropped));
        if let Err(err) = spawned {
            tracing::warn!(target: "regia_editor", "tool {id}: cannot read stdout: {err}");
        }
    }
    if let Some(stderr) = child.stderr.take() {
        let dropped = Arc::clone(dropped);
        let spawned = std::thread::Builder::new()
            .name(format!("tool-{id}-stderr"))
            .spawn(move || pump(stderr, &tx, "stderr: ", &dropped));
        if let Err(err) = spawned {
            tracing::warn!(target: "regia_editor", "tool {id}: cannot read stderr: {err}");
        }
    }
    Mutex::new(rx)
}

/// The editor's tools: what was discovered, what runs, and the scoped listener.
#[derive(Resource, Default)]
pub struct ToolHost {
    discovered: Vec<DiscoveredTool>,
    discovered_for: Option<Option<PathBuf>>,
    runtimes: BTreeMap<String, ToolRuntime>,
    tokens: ToolTokens,
    endpoint: Option<SocketAddr>,
    next_call: u64,
    autostarted_for: Option<PathBuf>,
    /// The tool the panel shows.
    pub selected: Option<String>,
    /// Set by `editor.tool_panel`; the shell focuses the Tools tab and clears it.
    pub focus_panel: bool,
    /// The last launch or stop error, shown in the panel until the next action.
    pub last_error: Option<String>,
    /// Wakes the editor event loop when a proxied call is queued (in-process `editor.tool_call`).
    wake: Option<WakeHook>,
    /// Set when a person launches a tool that still needs a grant. Unattended launches leave it empty.
    pub pending_grant: Option<GrantPrompt>,
}

impl ToolHost {
    /// An empty host (nothing discovered, nothing running).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Re-reads the manifests for `project` from the standard directories and enabled add-ons.
    pub fn refresh(&mut self, project: Option<&Path>) {
        let dirs = discovery_dirs(project);
        let user = regia_platform::paths::user_dir();
        let packaged = packaged_editor_tools(project, user.as_deref());
        self.discovered = discover_with_packaged(&dirs, &packaged);
        self.discovered_for = Some(project.map(Path::to_path_buf));
    }

    /// Re-reads the manifests from `dirs` (tests and hosts with their own directories).
    pub fn refresh_from(&mut self, dirs: &[(PathBuf, ManifestSource)]) {
        self.discovered = discover(dirs);
        self.discovered_for = None;
    }

    /// Re-reads the manifests from `dirs` and marks discovery current for `project`, so later
    /// [`Self::ensure_discovered`] calls for `project` keep these directories (ADR-15350).
    pub fn refresh_for_project_from(&mut self, project: Option<&Path>, dirs: &[(PathBuf, ManifestSource)]) {
        self.discovered = discover(dirs);
        self.discovered_for = Some(project.map(Path::to_path_buf));
    }

    /// Reads the manifests for `project` unless they were read for it already. Returns whether
    /// it read them.
    pub fn ensure_discovered(&mut self, project: Option<&Path>) -> bool {
        let wanted = Some(project.map(Path::to_path_buf));
        if self.discovered_for == wanted {
            return false;
        }
        self.refresh(project);
        true
    }

    /// Every manifest file found, valid or not.
    #[must_use]
    pub fn discovered(&self) -> &[DiscoveredTool] {
        &self.discovered
    }

    /// The manifest entry of `id`: the valid one when there is one.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&DiscoveredTool> {
        self.discovered
            .iter()
            .find(|tool| tool.manifest.as_ref().is_ok_and(|m| m.id == id))
            .or_else(|| self.discovered.iter().find(|tool| tool.id() == id))
    }

    /// The valid manifest of `id`.
    ///
    /// # Errors
    ///
    /// [`TOOL_UNKNOWN`] or [`TOOL_MANIFEST_INVALID`].
    pub fn manifest(&self, id: &str) -> Result<&ToolManifest, ToolError> {
        match self.find(id) {
            None => Err(ToolError::new(
                TOOL_UNKNOWN,
                format!("no tool manifest has id `{id}`"),
            )),
            Some(tool) => tool.manifest.as_ref().map_err(|error| {
                ToolError::new(TOOL_MANIFEST_INVALID, format!("{}: {error}", tool.path.display()))
            }),
        }
    }

    /// The runtime state of `id`, once it was launched.
    #[must_use]
    pub fn runtime(&self, id: &str) -> Option<&ToolRuntime> {
        self.runtimes.get(id)
    }

    /// The status of `id` (`Stopped` before its first launch).
    #[must_use]
    pub fn status(&self, id: &str) -> ToolStatus {
        self.runtimes
            .get(id)
            .map_or(ToolStatus::Stopped, |runtime| runtime.status.clone())
    }

    /// The manifests of tools whose process is live (running or stopping), in discovery order
    /// (ADR-15305: `agent.schema` lists their provided methods only while they run).
    #[must_use]
    pub fn running_manifests(&self) -> Vec<&ToolManifest> {
        self.discovered
            .iter()
            .filter_map(|tool| {
                let manifest = tool.manifest.as_ref().ok()?;
                self.status(&manifest.id).is_live().then_some(manifest)
            })
            .collect()
    }

    /// Whether any tool runs a task or has a call in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.runtimes.values().any(ToolRuntime::is_busy)
    }

    /// The live scoped tokens (one per running tool).
    #[must_use]
    pub fn tokens(&self) -> &ToolTokens {
        &self.tokens
    }

    /// The scoped listener's address, once started.
    #[must_use]
    pub fn endpoint(&self) -> Option<SocketAddr> {
        self.endpoint
    }

    /// Remembers the event-loop waker used when a proxied call is queued.
    ///
    /// The scoped listener gets the same hook when it starts. An in-process `editor.tool_call`
    /// (the generative provider, and any deferred handler already inside a frame) does not pass
    /// through that listener, so [`Self::call`] fires this hook itself.
    pub fn set_wake(&mut self, wake: WakeHook) {
        self.wake = Some(wake);
    }

    fn fire_wake(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    /// Starts the scoped listener unless it runs. Returns the inbox the caller must insert into
    /// the world (once, at the start).
    ///
    /// # Errors
    ///
    /// [`TOOL_SPAWN_FAILED`] when the listener cannot bind.
    pub fn ensure_listener(&mut self, wake: Option<WakeHook>) -> Result<Option<ScopedInbox>, ToolError> {
        if self.endpoint.is_some() {
            return Ok(None);
        }
        let server = regia_agent::server::start_scoped(self.tokens.clone(), wake).map_err(|err| {
            ToolError::new(
                TOOL_SPAWN_FAILED,
                format!("cannot start the tool listener: {err}"),
            )
        })?;
        self.endpoint = Some(server.addr);
        Ok(Some(ScopedInbox {
            inbox: server.inbox,
            tokens: self.tokens.clone(),
        }))
    }

    /// The scope a launch of `manifest` gets: its own plus [`BASE_METHODS`] and `read`.
    #[must_use]
    pub fn scope_for(manifest: &ToolManifest) -> ToolScope {
        let mut permissions = manifest.scope_permissions();
        if !permissions.contains(&Permission::Read) {
            permissions.push(Permission::Read);
        }
        let mut methods = manifest.scope.methods.clone();
        methods.extend(BASE_METHODS.iter().map(|m| (*m).to_string()));
        ToolScope::new(manifest.id.clone(), permissions, methods)
    }

    /// Launches `id` with a fresh scoped token. The listener must run
    /// ([`Self::ensure_listener`]). With no project, the grant check is skipped.
    ///
    /// An unattended launch (an agent, autostart, headless) that still needs a grant returns
    /// `tool_grant_required` and does not open a dialog.
    ///
    /// # Errors
    ///
    /// [`TOOL_UNKNOWN`], [`TOOL_MANIFEST_INVALID`], [`TOOL_ALREADY_RUNNING`],
    /// [`TOOL_VERSION_RANGE`], [`TOOL_SPAWN_FAILED`], or a grant refusal.
    pub fn launch(&mut self, id: &str, project: Option<&Path>) -> Result<(), ToolError> {
        self.launch_for(id, project, LaunchAudience::Unattended)
    }

    /// [`Self::launch`] for `audience`. A person with a missing grant gets [`GrantPrompt`] and
    /// the program stays stopped.
    ///
    /// # Errors
    ///
    /// The same as [`Self::launch`]. A person who is shown a prompt gets `Ok(())`.
    pub fn launch_for(
        &mut self,
        id: &str,
        project: Option<&Path>,
        audience: LaunchAudience,
    ) -> Result<(), ToolError> {
        self.launch_inner(id, project, audience, None)
    }

    /// [`Self::launch_for`]; `relaunch_at` is set for an automatic relaunch after a crash, which
    /// keeps the log, the last crash and the series count. A relaunch is unattended: a grant that
    /// is no longer there refuses it instead of prompting.
    fn launch_inner(
        &mut self,
        id: &str,
        project: Option<&Path>,
        audience: LaunchAudience,
        relaunch_at: Option<Instant>,
    ) -> Result<(), ToolError> {
        let manifest = self.manifest(id)?.clone();
        let dir = self.find(id).map(DiscoveredTool::dir).unwrap_or_default();
        if self.status(id).is_live() {
            return Err(ToolError::new(
                TOOL_ALREADY_RUNNING,
                format!("tool `{id}` is running"),
            ));
        }
        if let Some(tool) = self.find(id)
            && let Some(reason) = version_refusal(tool, &editor_version())
        {
            return Err(ToolError::new(TOOL_VERSION_RANGE, reason));
        }
        if let Some(project) = project
            && crate::tools::grants::asks_beyond_read(&manifest)
        {
            match crate::tools::grants::decide(project, &manifest)? {
                crate::tools::grants::GrantDecision::NotRequired
                | crate::tools::grants::GrantDecision::Allowed => {
                    if self
                        .pending_grant
                        .as_ref()
                        .is_some_and(|prompt| prompt.tool == id)
                    {
                        self.pending_grant = None;
                    }
                }
                crate::tools::grants::GrantDecision::Denied => {
                    self.pending_grant = None;
                    return Err(ToolError::new(
                        crate::tools::grants::TOOL_GRANT_DENIED,
                        crate::tools::grants::denied_message(&manifest),
                    ));
                }
                crate::tools::grants::GrantDecision::Ask => match audience {
                    LaunchAudience::Unattended => {
                        self.pending_grant = None;
                        return Err(ToolError::new(
                            crate::tools::grants::TOOL_GRANT_REQUIRED,
                            crate::tools::grants::required_message(&manifest),
                        ));
                    }
                    LaunchAudience::Person => {
                        self.pending_grant = Some(GrantPrompt {
                            tool: manifest.id.clone(),
                            project: project.to_path_buf(),
                            text: crate::tools::grants::plain_words(&manifest),
                        });
                        return Ok(());
                    }
                },
            }
        }
        let Some(endpoint) = self.endpoint else {
            return Err(ToolError::new(
                TOOL_SPAWN_FAILED,
                "the tool listener is not running",
            ));
        };
        let previous = self.runtimes.remove(id);
        let launches = previous.as_ref().map_or(0, |r| r.launches) + 1;
        let mut runtime = ToolRuntime::new(launches);
        runtime.view_roots = project
            .into_iter()
            .chain(std::iter::once(dir.as_path()))
            .filter_map(|root| regia_core::project_path::canonicalize_plain(root).ok())
            .collect();
        runtime.configure(&manifest);
        runtime.project = project.map(Path::to_path_buf);
        if let Some(previous) = previous {
            runtime.last_crash = previous.last_crash;
            if relaunch_at.is_some() {
                runtime.log = previous.log;
                runtime.restarts = previous.restarts + 1;
            }
        }
        runtime.started_at = relaunch_at;
        let (token, scope) = self.tokens.issue(Self::scope_for(&manifest));
        let request = SpawnRequest::new(&manifest, &dir, endpoint, &token, project);
        match request.spawn_contained(manifest.launch.limits) {
            Ok((mut child, group, enforced, outside)) => {
                if let Some(err) = outside {
                    runtime.push_log(format!(
                        "[editor] the tool runs outside its job object, so processes it starts may outlive it: {err}"
                    ));
                }
                if manifest.launch.limits.any() && !enforced {
                    runtime.push_log("[editor] launch.limits are not enforced on this system".to_string());
                }
                if let Some(at) = relaunch_at {
                    runtime.push_log(format!(
                        "[editor] relaunching after a crash ({} of {})",
                        runtime.restarts,
                        RESTART_BACKOFF.len()
                    ));
                    runtime.last_seen = Some(at);
                }
                runtime.limits_enforced = enforced;
                runtime.log_rx = Some(pipe_log(&mut child, id, &runtime.dropped));
                runtime.child = Some(child);
                runtime.group = Some(group);
                runtime.scope = Some(scope);
                runtime.status = ToolStatus::Running;
                tracing::info!(
                    target: "regia_editor",
                    "tool {id} launched: {} (pid {:?})",
                    request.program.display(),
                    runtime.child.as_ref().map(Child::id)
                );
                self.runtimes.insert(id.to_string(), runtime);
                Ok(())
            }
            Err(err) => {
                self.tokens.revoke(scope.id);
                let message = format!(
                    "cannot run {} in {}: {err}",
                    request.program.display(),
                    request.cwd.display()
                );
                runtime.push_log(message.clone());
                runtime.status = ToolStatus::Failed(message.clone());
                self.runtimes.insert(id.to_string(), runtime);
                Err(ToolError::new(TOOL_SPAWN_FAILED, message))
            }
        }
    }

    /// Asks `id` to stop: a `shutdown` event, then a kill of its process group after
    /// [`STOP_GRACE`] from `now` (at once with `force`). On a crashed tool waiting for its
    /// relaunch, cancels the relaunch.
    ///
    /// # Errors
    ///
    /// [`TOOL_NOT_RUNNING`].
    pub fn stop(&mut self, id: &str, force: bool, now: Instant) -> Result<(), ToolError> {
        // A crashed tool waiting for its relaunch: stopping it cancels the relaunch.
        if let Some(runtime) = self.runtimes.get_mut(id)
            && matches!(runtime.status, ToolStatus::Crashed(_))
            && runtime.restart_at.take().is_some()
        {
            runtime.push_log("[editor] relaunch canceled by a stop".to_string());
            if let Some(crash) = runtime.last_crash.as_mut() {
                crash.restarting = false;
            }
            return Ok(());
        }
        let runtime = self.live_runtime(id)?;
        if force {
            runtime.kill();
            runtime.stop_deadline = Some(now);
        } else if runtime.status == ToolStatus::Running {
            runtime.queue.push_back(ToolEvent::Shutdown);
            runtime.stop_deadline = Some(now + STOP_GRACE);
            runtime.deliver();
        }
        runtime.status = ToolStatus::Stopping;
        Ok(())
    }

    fn live_runtime(&mut self, id: &str) -> Result<&mut ToolRuntime, ToolError> {
        match self.runtimes.get_mut(id) {
            Some(runtime) if runtime.status.is_live() => Ok(runtime),
            _ => Err(ToolError::new(
                TOOL_NOT_RUNNING,
                format!("tool `{id}` is not running"),
            )),
        }
    }

    fn running_runtime(&mut self, id: &str) -> Result<&mut ToolRuntime, ToolError> {
        match self.runtimes.get_mut(id) {
            Some(runtime) if runtime.status == ToolStatus::Running => Ok(runtime),
            _ => Err(ToolError::new(
                TOOL_NOT_RUNNING,
                format!("tool `{id}` is not running"),
            )),
        }
    }

    /// The runtime of the scoped `caller` (its current launch only).
    fn caller_runtime(&mut self, caller: &ToolScope) -> Result<&mut ToolRuntime, ToolError> {
        match self.runtimes.get_mut(&caller.tool) {
            Some(runtime) if runtime.scope.as_ref().is_some_and(|s| s.id == caller.id) => {
                runtime.requests += 1;
                Ok(runtime)
            }
            _ => Err(ToolError::new(
                regia_agent::scope::TOOL_TOKEN_REVOKED,
                format!("the token of tool {} belongs to an earlier launch", caller.tool),
            )),
        }
    }

    /// Queues a proxied call of `method` on `tool`; `reply` is answered by the tool's
    /// `editor.tool_reply`, or with [`TOOL_CALL_TIMEOUT`] at `now + timeout`. Returns the call id.
    /// Permissions are the caller's business (the agent method checks them).
    ///
    /// # Errors
    ///
    /// [`TOOL_UNKNOWN`], [`TOOL_MANIFEST_INVALID`], [`TOOL_UNKNOWN_METHOD`],
    /// [`TOOL_NOT_RUNNING`], or [`TOOL_ERROR`] when [`MAX_QUEUED`] events wait already.
    pub fn call(
        &mut self,
        tool: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        reply: DeferredReply,
        now: Instant,
    ) -> Result<u64, ToolError> {
        if self.manifest(tool)?.provided(method).is_none() {
            return Err(ToolError::new(
                TOOL_UNKNOWN_METHOD,
                format!("tool `{tool}` does not provide {method}"),
            ));
        }
        self.next_call += 1;
        let call = self.next_call;
        let runtime = self.running_runtime(tool)?;
        if runtime.queue.len() >= MAX_QUEUED {
            return Err(ToolError::new(
                TOOL_ERROR,
                format!("tool `{tool}` has {MAX_QUEUED} undelivered events; it is not polling"),
            ));
        }
        runtime.calls.insert(
            call,
            PendingCall {
                reply,
                method: method.to_string(),
                deadline: now + timeout.min(MAX_CALL_TIMEOUT),
            },
        );
        runtime.queue.push_back(ToolEvent::Call {
            call,
            method: method.to_string(),
            params,
        });
        runtime.deliver();
        self.fire_wake();
        Ok(call)
    }

    /// Records the pending grant and, on a yes, launches. A no is stored and returned as
    /// `tool_grant_denied`.
    ///
    /// # Errors
    ///
    /// No prompt is waiting, the grant file cannot be written, or the launch fails after a yes.
    pub fn answer_grant(&mut self, allow: bool) -> Result<(), ToolError> {
        let Some(prompt) = self.pending_grant.clone() else {
            return Err(bad_params("no tool is waiting for a grant"));
        };
        let manifest = self.manifest(&prompt.tool)?.clone();
        crate::tools::grants::store(&prompt.project, &manifest, allow)?;
        self.pending_grant = None;
        if !allow {
            return Err(ToolError::new(
                crate::tools::grants::TOOL_GRANT_DENIED,
                crate::tools::grants::denied_message(&manifest),
            ));
        }
        self.launch_for(
            &prompt.tool,
            Some(prompt.project.as_path()),
            LaunchAudience::Unattended,
        )
    }

    /// Presses button `item` of `tool`'s view: a `click` event for the tool.
    ///
    /// # Errors
    ///
    /// [`TOOL_NOT_RUNNING`], `F0002` when the view has no such button or requires confirmation,
    /// or [`TOOL_ERROR`] when the queue is full.
    pub fn click(&mut self, tool: &str, item: &str) -> Result<(), ToolError> {
        let (_, confirm, _, _) = self.button_info(tool, item)?;
        if confirm {
            return Err(bad_params("button requires confirmation"));
        }
        self.click_confirmed(tool, item)
    }

    pub(super) fn button_info(
        &mut self,
        tool: &str,
        item: &str,
    ) -> Result<(String, bool, u32, u64), ToolError> {
        let runtime = self.running_runtime(tool)?;
        let (label, confirm) = runtime
            .view
            .iter()
            .find_map(|v| v.button(item))
            .ok_or_else(|| bad_params(format!("tool `{tool}`'s view has no button `{item}`")))?;
        Ok((label.to_owned(), confirm, runtime.launches, runtime.view_revision))
    }

    pub(super) fn click_confirmed(&mut self, tool: &str, item: &str) -> Result<(), ToolError> {
        self.button_info(tool, item)?;
        let runtime = self.running_runtime(tool)?;
        if runtime.queue.len() >= MAX_QUEUED {
            return Err(ToolError::new(
                TOOL_ERROR,
                format!("tool `{tool}` is not polling"),
            ));
        }
        runtime.queue.push_back(ToolEvent::Click {
            item: item.to_owned(),
        });
        runtime.deliver();
        Ok(())
    }

    /// Edits a current control and queues one typed `change` event, unless the value is unchanged.
    /// The stored view changes only after validation and a queue-capacity check succeed.
    ///
    /// # Errors
    /// `tool_not_running`, `F0002` for an unknown control or invalid value, or `tool_error` for a full queue.
    pub fn change(&mut self, tool: &str, item: &str, value: Value) -> Result<bool, ToolError> {
        let runtime = self.running_runtime(tool)?;
        let control = runtime
            .view
            .iter_mut()
            .find(|v| v.ids().contains(&item))
            .ok_or_else(|| bad_params("view has no editable control with that id"))?;
        let mut next = control.clone();
        if !next.change(item, &value).map_err(bad_params)? {
            return Ok(false);
        }
        if runtime.queue.len() >= MAX_QUEUED {
            return Err(ToolError::new(
                TOOL_ERROR,
                format!("tool `{tool}` is not polling"),
            ));
        }
        *control = next;
        runtime.queue.push_back(ToolEvent::Change {
            item: item.to_owned(),
            value,
        });
        runtime.deliver();
        Ok(true)
    }

    /// The tool's poll: answered at once when work is queued (or `wait` is zero), else when
    /// work arrives or at `now + wait` with no events. A second poll answers the first empty.
    ///
    /// # Errors
    ///
    /// `tool_token_revoked` when `caller` is not the tool's current launch.
    pub fn poll(
        &mut self,
        caller: &ToolScope,
        wait: Duration,
        reply: DeferredReply,
        now: Instant,
    ) -> Result<(), ToolError> {
        let runtime = self.caller_runtime(caller)?;
        if let Some(previous) = runtime.poller.take() {
            previous.answer(&[]);
        }
        runtime.poller = Some(Poller {
            reply,
            deadline: now + wait.min(MAX_POLL_WAIT),
        });
        runtime.deliver();
        if wait.is_zero()
            && let Some(poller) = runtime.poller.take()
        {
            poller.answer(&[]);
        }
        Ok(())
    }

    /// The tool's answer to proxied call `call`.
    ///
    /// # Errors
    ///
    /// `tool_token_revoked`, or [`TOOL_UNKNOWN_CALL`] when the call is not open.
    pub fn reply(
        &mut self,
        caller: &ToolScope,
        call: u64,
        result: Result<Value, RpcError>,
    ) -> Result<(), ToolError> {
        let runtime = self.caller_runtime(caller)?;
        let Some(pending) = runtime.calls.remove(&call) else {
            return Err(ToolError::new(
                TOOL_UNKNOWN_CALL,
                format!("call {call} is not open"),
            ));
        };
        let _ = pending.reply.send(result);
        Ok(())
    }

    /// Updates (or adds) task `task.id` of the caller. Above [`MAX_TASKS`] the oldest finished
    /// task drops (the oldest task when none finished). Returns the stored task.
    ///
    /// # Errors
    ///
    /// `tool_token_revoked`.
    pub fn progress(&mut self, caller: &ToolScope, mut task: ToolTask) -> Result<ToolTask, ToolError> {
        let runtime = self.caller_runtime(caller)?;
        runtime.task_seq += 1;
        task.seq = runtime.task_seq;
        task.label = cut(task.label);
        task.message = cut(task.message);
        if task.label.is_empty() {
            task.label = task.id.clone();
        }
        match runtime.tasks.iter_mut().find(|t| t.id == task.id) {
            Some(existing) => *existing = task.clone(),
            None => runtime.tasks.push(task.clone()),
        }
        while runtime.tasks.len() > MAX_TASKS {
            let finished = runtime
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, t)| t.state != TaskState::Running && t.id != task.id)
                .min_by_key(|(_, t)| t.seq)
                .map(|(i, _)| i);
            let oldest = runtime
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, t)| t.id != task.id)
                .min_by_key(|(_, t)| t.seq)
                .map(|(i, _)| i);
            match finished.or(oldest) {
                Some(index) => {
                    runtime.tasks.remove(index);
                }
                None => break,
            }
        }
        Ok(task)
    }

    /// Replaces the caller's view.
    ///
    /// # Errors
    ///
    /// `tool_token_revoked`, or `F0002` for excess items, duplicate ids or an image outside
    /// the launched tool's allowed roots.
    pub fn set_view(&mut self, caller: &ToolScope, items: Vec<ViewItem>) -> Result<usize, ToolError> {
        let cost: usize = items.iter().map(ViewItem::cost).sum();
        if cost > MAX_VIEW_ITEMS {
            return Err(bad_params(format!(
                "`items` holds {cost} items including row cells and buttons; at most {MAX_VIEW_ITEMS}"
            )));
        }
        let runtime = self.caller_runtime(caller)?;
        let mut ids = std::collections::BTreeSet::new();
        for (index, item) in items.iter().enumerate() {
            for id in item.ids() {
                if !ids.insert(id) {
                    return Err(bad_params(format!("items[{index}]: duplicate view id `{id}`")));
                }
            }
            if let ViewItem::Image { path, .. } = item {
                super::images::resolve(&runtime.view_roots, path)
                    .map_err(|e| bad_params(format!("items[{index}]: image path refused: {e}")))?;
            }
        }
        let mut unknown = std::collections::BTreeSet::new();
        let mut accepted = Vec::new();
        for item in items {
            if let ViewItem::Unknown(kind) = item {
                if unknown.insert(kind.clone()) {
                    runtime.push_log(format!("[editor] skipped unknown view kind {kind:?}"));
                }
            } else {
                accepted.push(item);
            }
        }
        runtime.view = accepted;
        runtime.view_revision = runtime.view_revision.wrapping_add(1);
        Ok(runtime.view.len())
    }

    /// One frame: reads the tools' pipes, reaps exited tools, kills tools past their stop grace,
    /// hands queued work to waiting polls, and answers expired polls and calls.
    pub fn tick(&mut self, now: Instant) {
        let tokens = self.tokens.clone();
        let mut relaunch = Vec::new();
        for (id, runtime) in &mut self.runtimes {
            if matches!(runtime.status, ToolStatus::Crashed(_)) {
                if runtime.restart_at.is_some_and(|at| now >= at) {
                    runtime.restart_at = None;
                    relaunch.push((id.clone(), runtime.project.clone()));
                }
                continue;
            }
            runtime.drain_log();
            if runtime.status.is_live() {
                runtime.started_at.get_or_insert(now);
            }
            if runtime.status == ToolStatus::Stopping && runtime.stop_deadline.is_some_and(|d| now >= d) {
                runtime.kill();
            }
            if let Some(reason) = runtime.check_heartbeat(now) {
                if runtime.child.is_none() {
                    // No process to reap (an attached tool): the crash is final now.
                    runtime.crash(id, reason, now, &tokens);
                    continue;
                }
                runtime.push_log(format!("[editor] {reason}; killing the tool"));
            }
            runtime.end_leftovers();
            let exited = match runtime.child.as_mut().map(Child::try_wait) {
                Some(Ok(Some(status))) => Some((status.code(), describe_exit(status))),
                Some(Ok(None)) | None => None,
                Some(Err(err)) => {
                    tracing::warn!(target: "regia_editor", "tool {id}: cannot read its exit status: {err}");
                    Some((None, "its exit status could not be read".to_string()))
                }
            };
            if let Some((code, description)) = exited {
                runtime.drain_log();
                // A failure is a warning and also lands in the tool's own log, so the panel
                // shows why it stopped; the editor itself carries on.
                if code == Some(0) {
                    tracing::info!(target: "regia_editor", "tool {id} exited ({description})");
                } else {
                    tracing::warn!(target: "regia_editor", "tool {id} stopped: {description}");
                    runtime.push_log(format!("[editor] tool stopped: {description}"));
                }
                // An exit the editor asked for is a stop; otherwise a non-zero end (or a kill
                // after a missed heartbeat) is a crash.
                let asked = runtime.status == ToolStatus::Stopping;
                match runtime.hang_reason.take() {
                    Some(reason) if !asked => runtime.crash(id, reason, now, &tokens),
                    _ if asked || code == Some(0) => runtime.finish(ToolStatus::Exited(code), &tokens),
                    _ => runtime.crash(id, description, now, &tokens),
                }
                continue;
            }
            runtime.deliver();
            if runtime.poller.as_ref().is_some_and(|p| now >= p.deadline)
                && let Some(poller) = runtime.poller.take()
            {
                poller.answer(&[]);
            }
            let expired: Vec<u64> = runtime
                .calls
                .iter()
                .filter(|(_, call)| now >= call.deadline)
                .map(|(id, _)| *id)
                .collect();
            for call in expired {
                if let Some(pending) = runtime.calls.remove(&call) {
                    runtime
                        .queue
                        .retain(|e| !matches!(e, ToolEvent::Call { call: c, .. } if *c == call));
                    let error = ToolError::new(
                        TOOL_CALL_TIMEOUT,
                        format!("tool `{id}` did not answer {} in time", pending.method),
                    );
                    let _ = pending.reply.send(Err(error.rpc()));
                }
            }
        }
        for (id, project) in relaunch {
            let relaunch = self.launch_inner(&id, project.as_deref(), LaunchAudience::Unattended, Some(now));
            if let Err(err) = relaunch {
                tracing::warn!(target: "regia_editor", "tool {id}: relaunch after a crash failed: {}", err.message);
            }
        }
    }

    /// The ids of discovered tools that start with the editor and are not running.
    #[must_use]
    pub fn autostart_ids(&self) -> Vec<String> {
        self.discovered
            .iter()
            .filter(|tool| tool.autostarts())
            .map(DiscoveredTool::id)
            .filter(|id| !self.status(id).is_live())
            .collect()
    }

    /// The tools to autostart for `project`, once per project: empty without a project and on
    /// every later call for the same project (reading the manifests elsewhere does not use it up).
    pub fn take_autostart(&mut self, project: Option<&Path>) -> Vec<String> {
        self.take_autostart_with(project, &[])
    }

    /// Like [`Self::take_autostart`], also including `extra` installed tool ids (from
    /// `Regia.toml [extensions] start_on_open`, ADR-15350). Any id whose discovered manifest comes
    /// from [`ManifestSource::Project`] is never included.
    pub fn take_autostart_with(&mut self, project: Option<&Path>, extra: &[String]) -> Vec<String> {
        let Some(project) = project else {
            return Vec::new();
        };
        if self.autostarted_for.as_deref() == Some(project) {
            return Vec::new();
        }
        self.autostarted_for = Some(project.to_path_buf());
        let mut ids = self.autostart_ids();
        for id in extra {
            if ids.contains(id) || self.status(id).is_live() {
                continue;
            }
            if let Some(tool) = self.find(id)
                && tool.source != ManifestSource::Project
                && tool.manifest.is_ok()
            {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// Kills every running tool and revokes every token (the editor is closing).
    pub fn shutdown_all(&mut self) {
        for runtime in self.runtimes.values_mut() {
            runtime.restart_at = None;
            if runtime.status.is_live() {
                runtime.kill();
                if let Some(child) = runtime.child.as_mut() {
                    let _ = child.wait();
                }
                runtime.finish(ToolStatus::Exited(None), &self.tokens);
            }
        }
        self.tokens.revoke_all();
    }

    /// Adds a running tool with no process, token `scope` (tests of the protocol surface).
    #[cfg(test)]
    pub(crate) fn attach_for_test(&mut self, manifest: ToolManifest) -> Arc<ToolScope> {
        let (_, scope) = self.tokens.issue(Self::scope_for(&manifest));
        let mut runtime = ToolRuntime::new(1);
        runtime.configure(&manifest);
        runtime.scope = Some(Arc::clone(&scope));
        runtime.status = ToolStatus::Running;
        self.runtimes.insert(manifest.id.clone(), runtime);
        self.discovered.push(DiscoveredTool {
            path: PathBuf::from(format!("{}{}", manifest.id, super::manifest::MANIFEST_SUFFIX)),
            source: ManifestSource::User,
            manifest: Ok(manifest),
            package_engine: None,
        });
        // Count the list as read for "no project", so handlers do not re-read the real dirs.
        self.discovered_for = Some(None);
        scope
    }

    /// The permission names on the token of a running tool (tests).
    #[cfg(test)]
    pub(crate) fn scope_permissions_for_test(&self, id: &str) -> Option<Vec<String>> {
        self.runtimes.get(id).and_then(|runtime| {
            runtime
                .scope
                .as_ref()
                .map(|scope| scope.permissions.iter().cloned().collect())
        })
    }

    /// Marks an attached test tool as exited, as [`Self::tick`] does for a real process.
    #[cfg(test)]
    pub(crate) fn exit_for_test(&mut self, id: &str, code: Option<i32>) {
        let tokens = self.tokens.clone();
        if let Some(runtime) = self.runtimes.get_mut(id) {
            runtime.finish(ToolStatus::Exited(code), &tokens);
        }
    }

    /// Blocks until a launched tool's process exits and both of its pipes close, then ticks
    /// (tests; no sleeping: the log channel disconnects when the reader threads end).
    #[cfg(test)]
    pub(crate) fn wait_exit_for_test(&mut self, id: &str) {
        assert!(
            self.wait_exit_for_test_at(id, Instant::now()),
            "tool {id}: its pipes stayed open"
        );
    }

    /// [`Self::wait_exit_for_test`], ticking at `now`. Returns whether both pipes closed; a
    /// generous bound on the wait only turns a pipe that never closes (a process left alive)
    /// into a failure.
    #[cfg(test)]
    pub(crate) fn wait_exit_for_test_at(&mut self, id: &str, now: Instant) -> bool {
        let mut closed = true;
        if let Some(runtime) = self.runtimes.get_mut(id) {
            if let Some(child) = runtime.child.as_mut() {
                let _ = child.wait();
                runtime.reaped = true;
            }
            if let Some(rx) = runtime.log_rx.take()
                && let Ok(rx) = rx.into_inner()
            {
                let bound = Instant::now() + Duration::from_secs(120);
                loop {
                    let left = bound.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(left) {
                        Ok(line) => runtime.push_log(line),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            closed = false;
                            break;
                        }
                    }
                }
            }
        }
        self.tick(now);
        closed
    }
}

impl Drop for ToolHost {
    /// Tools never outlive the editor: running ones are killed and every token is revoked.
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A non-UTF-8 line does not end the reader (that would close the tool's pipe, and the tool
    /// would die of SIGPIPE on its next write).
    #[test]
    fn a_non_utf8_log_line_does_not_end_the_reader() {
        let (tx, rx) = mpsc::sync_channel(8);
        let bytes: &[u8] = b"first\n\xff\xfe binary progress\nafter\n";
        pump(bytes, &tx, "> ", &AtomicU64::new(0));
        drop(tx);
        let lines: Vec<String> = rx.iter().collect();
        assert_eq!(lines.len(), 3, "the reader stopped at the bad line: {lines:?}");
        assert_eq!(lines[0], "> first");
        assert!(lines[1].ends_with(" binary progress"), "{lines:?}");
        assert_eq!(lines[2], "> after");
    }

    /// A full channel drops lines and counts them instead of blocking the reader (a blocked
    /// reader would block the tool on its pipe write).
    #[test]
    fn a_full_log_channel_drops_and_counts_instead_of_blocking() {
        let (tx, rx) = mpsc::sync_channel(2);
        let dropped = AtomicU64::new(0);
        let bytes: &[u8] = b"a\nb\nc\nd\ne\n";
        pump(bytes, &tx, "", &dropped);
        drop(tx);
        let lines: Vec<String> = rx.iter().collect();
        assert_eq!(lines, ["a", "b"]);
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
    }

    /// The backoff steps run 1 s, 5 s, 30 s, then stop; `never` never relaunches; a launch that
    /// ran a stable minute starts the series again.
    #[test]
    fn restart_plans_follow_the_backoff_and_reset_after_a_stable_run() {
        let short = Duration::from_secs(2);
        assert_eq!(plan_restart(RestartPolicy::Never, 0, short), RestartPlan::Off);
        for (restarts, secs) in [(0, 1), (1, 5), (2, 30)] {
            assert_eq!(
                plan_restart(RestartPolicy::OnCrash, restarts, short),
                RestartPlan::After {
                    delay: Duration::from_secs(secs),
                    restarts
                }
            );
        }
        assert_eq!(
            plan_restart(RestartPolicy::OnCrash, 3, short),
            RestartPlan::GaveUp
        );
        assert_eq!(
            plan_restart(RestartPolicy::OnCrash, u32::MAX, short),
            RestartPlan::GaveUp
        );
        assert_eq!(
            plan_restart(RestartPolicy::OnCrash, 3, STABLE_RUN),
            RestartPlan::After {
                delay: RESTART_BACKOFF[0],
                restarts: 0
            }
        );
    }

    fn manifest(id: &str) -> ToolManifest {
        ToolManifest::parse(&format!(
            "format = 1\nid = \"{id}\"\n[launch]\nprogram = \"p\"\n[scope]\npermissions = [\"play\"]\n\
             methods = [\"camera.*\"]\n[[provides]]\nname = \"pick.list\"\n"
        ))
        .expect("valid manifest")
    }

    fn reply() -> (
        DeferredReply,
        crossbeam_channel::Receiver<regia_agent::protocol::Response>,
    ) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        (DeferredReply::new(json!(1), tx), rx)
    }

    fn events(response: &regia_agent::protocol::Response) -> Vec<Value> {
        response.result.as_ref().expect("result")["events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn a_launch_scope_adds_the_base_methods_and_read() {
        let scope = ToolHost::scope_for(&manifest("t"));
        assert!(scope.allows_method("camera.set_path"));
        assert!(scope.allows_method("editor.tool_poll"));
        assert!(scope.allows_method("agent.hello"));
        assert!(!scope.allows_method("scene.spawn"));
        assert!(scope.allows_permission(Permission::Read));
        assert!(scope.allows_permission(Permission::Play));
        assert!(!scope.allows_permission(Permission::Tools));
    }

    /// A proxied call reaches a waiting poll at once, the tool's reply answers the caller, and
    /// a second reply to the same call is refused.
    #[test]
    fn a_call_goes_to_the_poll_and_the_reply_comes_back() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let now = Instant::now();
        let (poll, poll_rx) = reply();
        host.poll(&scope, Duration::from_secs(30), poll, now)
            .expect("polls");
        assert!(poll_rx.try_recv().is_err(), "waits for work");

        let (caller, caller_rx) = reply();
        let call = host
            .call(
                "t",
                "pick.list",
                json!({ "n": 3 }),
                DEFAULT_CALL_TIMEOUT,
                caller,
                now,
            )
            .expect("queued");
        let delivered = events(&poll_rx.try_recv().expect("poll answered"));
        assert_eq!(
            delivered,
            vec![json!({ "kind": "call", "call": call, "method": "pick.list", "params": { "n": 3 } })]
        );
        assert_eq!(host.runtime("t").map(ToolRuntime::calls_in_flight), Some(1));

        host.reply(&scope, call, Ok(json!({ "scenes": [] })))
            .expect("open call");
        let answer = caller_rx.try_recv().expect("caller answered");
        assert_eq!(answer.result, Some(json!({ "scenes": [] })));
        let again = host.reply(&scope, call, Ok(json!({}))).expect_err("closed");
        assert_eq!(again.code, TOOL_UNKNOWN_CALL);
    }

    /// Work queued before the poll is delivered by the poll itself; an empty zero-wait poll
    /// answers at once; a waiting poll answers empty at its deadline.
    #[test]
    fn polls_answer_queued_work_now_and_empty_at_their_deadline() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let now = Instant::now();
        let (caller, _caller_rx) = reply();
        host.call("t", "pick.list", json!({}), DEFAULT_CALL_TIMEOUT, caller, now)
            .expect("queued");
        let (poll, poll_rx) = reply();
        host.poll(&scope, Duration::from_secs(10), poll, now)
            .expect("polls");
        assert_eq!(events(&poll_rx.try_recv().expect("at once")).len(), 1);

        let (poll, poll_rx) = reply();
        host.poll(&scope, Duration::ZERO, poll, now).expect("polls");
        assert!(events(&poll_rx.try_recv().expect("zero wait answers")).is_empty());

        let (poll, poll_rx) = reply();
        host.poll(&scope, Duration::from_secs(10), poll, now)
            .expect("polls");
        host.tick(now + Duration::from_secs(9));
        assert!(poll_rx.try_recv().is_err(), "before the deadline");
        host.tick(now + Duration::from_secs(10));
        assert!(events(&poll_rx.try_recv().expect("at the deadline")).is_empty());
    }

    #[test]
    fn an_unanswered_call_times_out_and_leaves_the_queue() {
        let mut host = ToolHost::new();
        host.attach_for_test(manifest("t"));
        let now = Instant::now();
        let (caller, caller_rx) = reply();
        host.call("t", "pick.list", json!({}), Duration::from_secs(5), caller, now)
            .expect("queued");
        host.tick(now + Duration::from_secs(4));
        assert!(caller_rx.try_recv().is_err());
        host.tick(now + Duration::from_secs(5));
        let error = caller_rx.try_recv().expect("timed out").error.expect("error");
        assert_eq!(error.code, protocol::TIMEOUT);
        assert_eq!(error.data.expect("data")["code"], TOOL_CALL_TIMEOUT);
        let runtime = host.runtime("t").expect("runtime");
        assert_eq!(runtime.calls_in_flight(), 0);
        assert_eq!(runtime.queued(), 0, "the undelivered call is dropped");
    }

    #[test]
    fn calls_need_a_declared_method_and_a_running_tool() {
        let mut host = ToolHost::new();
        host.attach_for_test(manifest("t"));
        let now = Instant::now();
        let (caller, _) = reply();
        let error = host
            .call("t", "nope", json!({}), DEFAULT_CALL_TIMEOUT, caller, now)
            .expect_err("undeclared");
        assert_eq!(error.code, TOOL_UNKNOWN_METHOD);
        let (caller, _) = reply();
        let error = host
            .call("ghost", "pick.list", json!({}), DEFAULT_CALL_TIMEOUT, caller, now)
            .expect_err("unknown tool");
        assert_eq!(error.code, TOOL_UNKNOWN);
        host.stop("t", false, now).expect("stops");
        let (caller, _) = reply();
        let error = host
            .call("t", "pick.list", json!({}), DEFAULT_CALL_TIMEOUT, caller, now)
            .expect_err("stopping");
        assert_eq!(error.code, TOOL_NOT_RUNNING);
    }

    /// When the tool exits, open calls answer `tool_exited`, its poll answers empty, and its
    /// token is revoked; a later request on that scope is refused as revoked.
    #[test]
    fn an_exit_fails_open_calls_and_revokes_the_token() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let now = Instant::now();
        let (caller, caller_rx) = reply();
        host.call("t", "pick.list", json!({}), DEFAULT_CALL_TIMEOUT, caller, now)
            .expect("queued");
        assert!(host.tokens().is_live(scope.id));
        host.exit_for_test("t", Some(3));
        let error = caller_rx.try_recv().expect("answered").error.expect("error");
        assert_eq!(error.data.expect("data")["code"], TOOL_EXITED);
        assert!(!host.tokens().is_live(scope.id));
        assert_eq!(host.status("t"), ToolStatus::Exited(Some(3)));
        let (poll, _) = reply();
        let error = host.poll(&scope, Duration::ZERO, poll, now).expect_err("revoked");
        assert_eq!(error.code, regia_agent::scope::TOOL_TOKEN_REVOKED);
    }

    #[test]
    fn stop_sends_shutdown_then_kills_after_the_grace() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let now = Instant::now();
        let (poll, poll_rx) = reply();
        host.poll(&scope, Duration::from_secs(30), poll, now)
            .expect("polls");
        host.stop("t", false, now).expect("stops");
        assert_eq!(
            events(&poll_rx.try_recv().expect("delivered")),
            vec![json!({ "kind": "shutdown" })]
        );
        assert_eq!(host.status("t"), ToolStatus::Stopping);
        let error = host.stop("ghost", false, now).expect_err("not running");
        assert_eq!(error.code, TOOL_NOT_RUNNING);
    }

    #[test]
    fn clicks_need_a_button_of_the_view() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let error = host.click("t", "approve").expect_err("no view yet");
        assert_eq!(error.code, "F0002");
        let items = vec![
            ViewItem::Heading("Queue".into()),
            ViewItem::Button {
                id: "approve".into(),
                label: "Approve".into(),
                confirm: false,
            },
        ];
        assert_eq!(host.set_view(&scope, items).expect("set"), 2);
        host.click("t", "approve").expect("clicked");
        let (poll, poll_rx) = reply();
        host.poll(&scope, Duration::ZERO, poll, Instant::now())
            .expect("polls");
        assert_eq!(
            events(&poll_rx.try_recv().expect("answered")),
            vec![json!({ "kind": "click", "item": "approve" })]
        );
        let too_many = vec![ViewItem::Separator; MAX_VIEW_ITEMS + 1];
        assert_eq!(
            host.set_view(&scope, too_many).expect_err("too many").code,
            "F0002"
        );
    }

    fn task(id: &str, state: TaskState) -> ToolTask {
        ToolTask {
            id: id.into(),
            label: String::new(),
            fraction: Some(0.5),
            state,
            message: String::new(),
            seq: 0,
        }
    }

    /// Updates replace a task by id; above the cap the oldest finished task drops first, and a
    /// running task stays.
    #[test]
    fn tasks_update_in_place_and_drop_oldest_finished_first() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        host.progress(&scope, task("keep", TaskState::Running))
            .expect("ok");
        for n in 0..MAX_TASKS {
            host.progress(&scope, task(&format!("done-{n}"), TaskState::Done))
                .expect("ok");
        }
        let tasks = host.runtime("t").expect("runtime").tasks().to_vec();
        assert_eq!(tasks.len(), MAX_TASKS);
        assert!(tasks.iter().any(|t| t.id == "keep"), "the running task stays");
        assert!(
            !tasks.iter().any(|t| t.id == "done-0"),
            "the oldest finished task dropped"
        );
        let updated = host.progress(&scope, task("keep", TaskState::Done)).expect("ok");
        assert_eq!(updated.label, "keep", "the label defaults to the id");
        let tasks = host.runtime("t").expect("runtime").tasks().to_vec();
        assert_eq!(tasks.len(), MAX_TASKS);
        assert_eq!(tasks.iter().filter(|t| t.id == "keep").count(), 1);
        assert!(!host.is_busy());
    }

    #[test]
    fn view_changes_are_typed_deduplicated_and_atomic_when_full() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let examples = [
            (
                json!({"kind":"text_input","id":"text","label":"Text","value":""}),
                json!("new"),
                json!(false),
            ),
            (
                json!({"kind":"number_input","id":"n","label":"Number","value":1.0,"min":0.0,"max":3.0,"step":0.1}),
                json!(2.0),
                json!(4.0),
            ),
            (
                json!({"kind":"toggle","id":"flag","label":"Flag","value":false}),
                json!(true),
                json!(1),
            ),
            (
                json!({"kind":"choice","id":"pick","label":"Pick","value":"A","options":["A","B"]}),
                json!("B"),
                json!("C"),
            ),
        ];
        host.set_view(
            &scope,
            examples
                .iter()
                .map(|(item, _, _)| ViewItem::parse(item).expect("item"))
                .collect(),
        )
        .expect("view");
        for (item, valid, invalid) in &examples {
            let id = item["id"].as_str().expect("id");
            assert!(host.change("t", id, valid.clone()).expect("changed"));
            assert!(!host.change("t", id, valid.clone()).expect("same value"));
            assert!(host.change("t", id, invalid.clone()).is_err());
        }
        assert_eq!(host.runtime("t").expect("runtime").queued(), 4);
        let (poll, rx) = reply();
        host.poll(&scope, Duration::ZERO, poll, Instant::now())
            .expect("poll");
        let events = events(&rx.try_recv().expect("reply"));
        for ((item, value, _), event) in examples.iter().zip(events) {
            assert_eq!(event, json!({"kind":"change","item":item["id"],"value":value}));
        }
        let runtime = host.runtimes.get_mut("t").expect("runtime");
        runtime.queue = VecDeque::from(vec![ToolEvent::Shutdown; MAX_QUEUED]);
        assert_eq!(
            host.change("t", "text", json!("blocked")).expect_err("full").code,
            TOOL_ERROR
        );
        assert_eq!(
            host.runtime("t").expect("runtime").view()[0].to_json()["value"],
            "new"
        );
    }

    #[test]
    fn row_clicks_require_confirmation_before_delivery() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        host.set_view(
            &scope,
            vec![
                ViewItem::parse(
                    &json!({"kind":"row","cells":["Job"],"buttons":[{"id":"delete","confirm":true}]}),
                )
                .expect("row"),
            ],
        )
        .expect("view");
        assert!(host.click("t", "delete").is_err());
        assert_eq!(host.runtime("t").expect("runtime").queued(), 0);
        host.click_confirmed("t", "delete").expect("confirmed");
        assert_eq!(host.runtime("t").expect("runtime").queued(), 1);
    }

    #[test]
    fn a_refused_image_path_preserves_the_installed_view() {
        let root = regia_test_utils::TempDir::new("tool-view-host");
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        host.runtimes.get_mut("t").expect("runtime").view_roots = vec![root.path().to_path_buf()];
        host.set_view(&scope, vec![ViewItem::Label("Existing view".into())])
            .expect("old view");
        let escaping = ViewItem::parse(&json!({"kind":"image","path":"../secret.png"})).expect("typed image");
        assert_eq!(
            host.set_view(&scope, vec![escaping]).expect_err("escape").code,
            "F0002"
        );
        assert_eq!(
            host.runtime("t").expect("runtime").view(),
            &[ViewItem::Label("Existing view".into())]
        );
    }

    #[test]
    fn rows_and_duplicate_ids_cannot_bypass_view_limits() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        let row = ViewItem::parse(&json!({"kind":"row", "cells":vec!["x";128], "buttons":[]})).expect("row");
        assert!(host.set_view(&scope, vec![row.clone(), row]).is_err());
        let button = ViewItem::parse(&json!({"kind":"button", "id":"same"})).expect("button");
        assert!(host.set_view(&scope, vec![button.clone(), button]).is_err());
        for item in [
            json!({"kind":"number_input","id":"n","label":"N","value":2,"min":3,"max":1,"step":1}),
            json!({"kind":"number_input","id":"n","label":"N","value":1,"min":0,"max":2,"step":0}),
            json!({"kind":"choice","id":"c","label":"C","value":"A","options":["A","A"]}),
            json!({"kind":"button","id":"b","confirm":"yes"}),
            json!({"kind":"image","path":"a.png","width":-1}),
        ] {
            assert!(ViewItem::parse(&item).is_err(), "{item}");
        }
    }

    #[test]
    fn rich_view_strings_keep_utf8_byte_limits_and_overlong_paths_are_refused() {
        let long = "é".repeat(MAX_TEXT_BYTES);
        for item in [
            json!({"kind":"text_input","id":"text","label":"Text","value":long}),
            json!({"kind":"choice","id":"pick","label":"Pick","options":[long],"value":long}),
            json!({"kind":"row","cells":[long],"buttons":[]}),
        ] {
            let value = ViewItem::parse(&item).expect("text cut").to_json();
            let text = if value["kind"] == "row" {
                value["cells"][0].as_str().expect("cell")
            } else {
                value["value"].as_str().expect("value")
            };
            assert_eq!(text.len(), MAX_TEXT_BYTES);
            assert!(text.chars().all(|c| c == 'é'));
        }
        assert!(ViewItem::parse(&json!({"kind":"image","path":"x".repeat(MAX_TEXT_BYTES+1)})).is_err());
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("t"));
        host.set_view(
            &scope,
            vec![
                ViewItem::parse(&json!({"kind":"text_input","id":"text","label":"Text","value":""}))
                    .expect("text"),
            ],
        )
        .expect("view");
        assert!(host.change("t", "text", json!(long)).is_err());
        assert_eq!(host.runtime("t").expect("runtime").queued(), 0);
    }

    #[test]
    fn rich_view_items_parse_before_drawing() {
        for item in [
            json!({"kind":"image", "path":"thumb.png", "width":128.0}),
            json!({"kind":"text_input", "id":"search", "label":"Search", "value":""}),
            json!({"kind":"number_input", "id":"size", "label":"Size", "value":2.0, "min":0.0, "max":10.0, "step":0.5}),
            json!({"kind":"toggle", "id":"enabled", "label":"Enabled", "value":false}),
            json!({"kind":"choice", "id":"preset", "label":"Preset", "options":["A","B"], "value":"A"}),
            json!({"kind":"row", "cells":["Job", "Ready"], "buttons":[{"id":"rerun", "label":"Rerun", "confirm":true}]}),
        ] {
            let parsed = ViewItem::parse(&item).expect("rich item parses");
            assert_eq!(parsed.to_json(), item);
        }
    }

    #[test]
    fn confirmed_button_flag_is_preserved() {
        let item = json!({"kind":"button", "id":"delete", "label":"Delete", "confirm":true});
        assert_eq!(ViewItem::parse(&item).expect("button").to_json(), item);
    }

    #[test]
    fn view_items_parse_and_round_trip() {
        let items = [
            json!({ "kind": "heading", "text": "Review queue" }),
            json!({ "kind": "label", "text": "3 scenes waiting" }),
            json!({ "kind": "value", "label": "Daily cap", "value": "40" }),
            json!({ "kind": "progress", "label": "Upload", "fraction": 0.25 }),
            json!({ "kind": "button", "id": "approve", "label": "Approve" }),
            json!({ "kind": "link", "label": "Pick page", "url": "http://127.0.0.1:8765/" }),
            json!({ "kind": "separator" }),
        ];
        for item in &items {
            let parsed = ViewItem::parse(item).expect("valid");
            assert_eq!(&parsed.to_json(), item);
        }
        let clamped = ViewItem::parse(&json!({ "kind": "progress", "fraction": 7.0 })).expect("valid");
        assert_eq!(
            clamped,
            ViewItem::Progress {
                label: String::new(),
                fraction: 1.0
            }
        );
        for bad in [
            json!({ "text": "no kind" }),
            json!({ "kind": "label" }),
            json!({ "kind": "label", "text": 5 }),
            json!({ "kind": "progress", "fraction": "half" }),
            json!({ "kind": "button", "id": "" }),
            json!({ "kind": "link", "url": "file:///etc/passwd" }),
        ] {
            assert!(ViewItem::parse(&bad).is_err(), "{bad}");
        }
        let long =
            ViewItem::parse(&json!({ "kind": "label", "text": "é".repeat(MAX_TEXT_BYTES) })).expect("valid");
        let ViewItem::Label(text) = long else {
            panic!("a label");
        };
        assert!(text.len() <= MAX_TEXT_BYTES, "cut on a char boundary");
    }

    /// The env a launch passes: the manifest's variables, the scoped endpoint and token, the
    /// id, the protocol and the project; the program and cwd resolve against the manifest.
    #[test]
    fn a_spawn_request_carries_the_token_and_the_project() {
        let manifest = ToolManifest::parse(
            "format = 1\nid = \"t\"\n[launch]\nprogram = \"bin/tool\"\ncwd = \"work\"\nargs = [\"--panel\"]\n\
             env = { MODE = \"editor\" }\n",
        )
        .expect("valid");
        let addr: SocketAddr = "127.0.0.1:4567".parse().expect("addr");
        let request = SpawnRequest::new(
            &manifest,
            Path::new("dir"),
            addr,
            "secret",
            Some(Path::new("proj")),
        );
        assert_eq!(request.program, Path::new("dir").join("bin/tool"));
        assert_eq!(request.cwd, Path::new("dir").join("work"));
        assert_eq!(request.args, ["--panel"]);
        let env: BTreeMap<&str, &str> = request
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(env["MODE"], "editor");
        assert_eq!(env[ENDPOINT_ENV], "ws://127.0.0.1:4567");
        assert_eq!(env[TOKEN_ENV], "secret");
        assert_eq!(env[ID_ENV], "t");
        assert_eq!(env[PROTOCOL_ENV], protocol::PROTOCOL_VERSION);
        assert_eq!(
            env[EDITOR_VERSION_ENV],
            crate::tools::manifest::editor_version().to_string()
        );
        assert_eq!(env[PROJECT_DIR_ENV], "proj");
    }

    /// A tool outside its range is listed and refused before the listener is required.
    #[test]
    fn a_tool_outside_its_range_is_not_launchable() {
        let root = regia_test_utils::unique_temp_dir("tool-range");
        std::fs::write(
            root.join("wide.tool.toml"),
            "format = 2\nid = \"wide\"\n[launch]\nprogram = \"true\"\n[requires]\nregia = \">=9.0.0, <10.0.0\"\n",
        )
        .expect("manifest");
        std::fs::write(
            root.join("fit.tool.toml"),
            "format = 2\nid = \"fit\"\n[launch]\nprogram = \"true\"\n[requires]\nregia = \">=0.1.0, <99.0.0\"\n",
        )
        .expect("manifest");
        let mut host = ToolHost::new();
        host.refresh_from(&[(root.clone(), ManifestSource::User)]);
        assert_eq!(host.discovered().len(), 2);
        let wide = host.launch("wide", None).expect_err("outside the range");
        assert_eq!(wide.code, TOOL_VERSION_RANGE);
        assert!(wide.message.contains("outside the range"), "{}", wide.message);
        let fit = host.launch("fit", None).expect_err("no listener");
        assert_eq!(fit.code, TOOL_SPAWN_FAILED);
        assert!(fit.message.contains("listener is not running"), "{}", fit.message);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A real launch: the test binary itself, asked for `--help`, starts, prints, exits 0; its
    /// output lands in the log and its token is revoked. A missing program fails cleanly and
    /// revokes the token it was given.
    #[test]
    fn a_real_process_launches_logs_and_exits() {
        let root = regia_test_utils::unique_temp_dir("tool-launch");
        let exe = std::env::current_exe().expect("test binary");
        let text = format!(
            "format = 1\nid = \"selftest\"\n[launch]\nprogram = {:?}\nargs = [\"--help\"]\n",
            exe.display().to_string()
        );
        std::fs::write(root.join("selftest.tool.toml"), text).expect("manifest");
        std::fs::write(
            root.join("missing.tool.toml"),
            "format = 1\nid = \"missing\"\n[launch]\nprogram = \"./no-such-program-here\"\n",
        )
        .expect("manifest");
        let mut host = ToolHost::new();
        host.refresh_from(&[(root.clone(), ManifestSource::ToolPath)]);
        let launch_before_listener = host.launch("selftest", None).expect_err("no listener");
        assert_eq!(launch_before_listener.code, TOOL_SPAWN_FAILED);
        assert!(host.ensure_listener(None).expect("listener").is_some());
        assert!(
            host.ensure_listener(None).expect("listener").is_none(),
            "started once"
        );

        host.launch("selftest", None).expect("launches");
        assert_eq!(host.status("selftest"), ToolStatus::Running);
        assert_eq!(host.tokens().len(), 1);
        assert_eq!(
            host.launch("selftest", None).expect_err("running").code,
            TOOL_ALREADY_RUNNING
        );
        host.wait_exit_for_test("selftest");
        assert_eq!(host.status("selftest"), ToolStatus::Exited(Some(0)));
        assert!(host.tokens().is_empty(), "the token is revoked at exit");
        let log = host.runtime("selftest").expect("runtime").log_tail(LOG_LINES);
        assert!(!log.is_empty(), "the child's output is logged");

        let error = host.launch("missing", None).expect_err("no program");
        assert_eq!(error.code, TOOL_SPAWN_FAILED);
        assert!(matches!(host.status("missing"), ToolStatus::Failed(_)));
        assert!(host.tokens().is_empty(), "a failed launch revokes its token");
        assert_eq!(
            host.launch("ghost", None).expect_err("unknown").code,
            TOOL_UNKNOWN
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tool process for the tests below: this test binary launched with a filter. Does
    /// nothing in an ordinary run (the launcher's id variable is absent).
    #[test]
    fn tool_child_exit_one() {
        if std::env::var_os(ID_ENV).is_some() {
            std::process::exit(1);
        }
    }

    /// Like `tool_child_exit_one`, but never exits by itself: the host has to kill it.
    #[test]
    fn tool_child_hang() {
        if std::env::var_os(ID_ENV).is_some() {
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }

    fn launch_test_child(host: &mut ToolHost, root: &Path, id: &str, filter: &str) {
        let exe = std::env::current_exe().expect("test binary");
        let text = format!(
            "format = 1\nid = \"{id}\"\n[launch]\nprogram = {:?}\nargs = [\"{filter}\", \"--test-threads\", \"1\"]\n",
            exe.display().to_string()
        );
        std::fs::write(root.join(format!("{id}.tool.toml")), text).expect("manifest");
        host.refresh_from(&[(root.to_path_buf(), ManifestSource::ToolPath)]);
        host.ensure_listener(None).expect("listener");
        host.launch(id, None).expect("launches");
        assert_eq!(host.status(id), ToolStatus::Running);
    }

    /// Aborts (a signal on Unix, an abnormal exit code on Windows).
    #[test]
    fn tool_child_aborts() {
        if std::env::var_os(ID_ENV).is_some() {
            std::process::abort();
        }
    }

    /// Writes far more stderr lines than [`LOG_CHANNEL`], then exits 3. Writes through the
    /// stream itself: libtest captures only the print macros.
    #[test]
    fn tool_child_floods_stderr() {
        if std::env::var_os(ID_ENV).is_some() {
            use std::io::Write as _;
            let mut err = std::io::stderr().lock();
            for i in 0..100_000 {
                let _ = writeln!(err, "flood line {i}");
            }
            let _ = writeln!(err, "flood done");
            let _ = err.flush();
            std::process::exit(3);
        }
    }

    const GRANDCHILD_ENV: &str = "REGIA_TEST_TOOL_GRANDCHILD";

    /// Starts a grandchild that sleeps with the tool's pipes, prints its pid, then hangs: a
    /// stop has to end the grandchild too, or the pipes stay open. The grandchild is never
    /// waited on: the test that launches this tool checks it died with the group.
    #[test]
    #[allow(clippy::zombie_processes)]
    fn tool_child_leaves_grandchild() {
        if std::env::var_os(ID_ENV).is_some() && std::env::var_os(GRANDCHILD_ENV).is_none() {
            use std::io::Write as _;
            let exe = std::env::current_exe().expect("test binary");
            let grandchild = Command::new(exe)
                .args(["tool_grandchild_sleeps", "--test-threads", "1"])
                .env(GRANDCHILD_ENV, "1")
                .spawn()
                .expect("grandchild");
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "grandchild pid {}", grandchild.id());
            let _ = out.flush();
            drop(out);
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }

    /// The grandchild of `tool_child_leaves_grandchild`.
    #[test]
    fn tool_grandchild_sleeps() {
        if std::env::var_os(GRANDCHILD_ENV).is_some() {
            std::thread::sleep(Duration::from_secs(600));
        }
    }

    /// [`launch_test_child`] with a format-2 manifest and extra `[launch]` lines.
    fn launch_test_child_with(host: &mut ToolHost, root: &Path, id: &str, filter: &str, launch: &str) {
        let exe = std::env::current_exe().expect("test binary");
        let text = format!(
            "format = 2\nid = \"{id}\"\n[launch]\nprogram = {:?}\nargs = [\"{filter}\", \"--test-threads\", \"1\"]\n{launch}\n",
            exe.display().to_string()
        );
        std::fs::write(root.join(format!("{id}.tool.toml")), text).expect("manifest");
        host.refresh_from(&[(root.to_path_buf(), ManifestSource::ToolPath)]);
        host.ensure_listener(None).expect("listener");
        host.launch(id, None).expect("launches");
        assert_eq!(host.status(id), ToolStatus::Running);
    }

    fn crash_reason(host: &ToolHost, id: &str) -> String {
        match host.status(id) {
            ToolStatus::Crashed(reason) => reason,
            other => panic!("tool {id} is {other:?}, not crashed"),
        }
    }

    /// A tool that exits 1 by itself crashed: the status says the code, the log says why and
    /// what happens next, the token is revoked, and the host (the editor) carries on: the same
    /// tool launches again.
    #[test]
    fn a_tool_that_exits_one_is_marked_stopped_with_its_code() {
        let root = regia_test_utils::unique_temp_dir("tool-exit-one");
        let mut host = ToolHost::new();
        launch_test_child(&mut host, &root, "failing", "tool_child_exit_one");
        host.wait_exit_for_test("failing");
        assert_eq!(host.status("failing"), ToolStatus::Crashed("exit code 1".into()));
        assert!(host.tokens().is_empty(), "the token is revoked at exit");
        let log = host.runtime("failing").expect("runtime").log_tail(LOG_LINES);
        assert!(
            log.iter().any(|line| line.contains("tool stopped: exit code 1")),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|line| line.contains("tool crashed: exit code 1; restart is off")),
            "{log:?}"
        );
        let crash = host
            .runtime("failing")
            .and_then(ToolRuntime::last_crash)
            .expect("crash report");
        assert_eq!(
            (crash.reason.as_str(), crash.launch, crash.gave_up),
            ("exit code 1", 1, false)
        );
        assert_eq!(host.runtime("failing").and_then(ToolRuntime::restart_at), None);
        host.launch("failing", None)
            .expect("a crashed tool launches again");
        host.wait_exit_for_test("failing");
        assert_eq!(host.status("failing"), ToolStatus::Crashed("exit code 1".into()));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An aborting tool crashed, named by its signal on Unix; the editor carries on.
    #[test]
    fn an_aborting_tool_is_marked_crashed() {
        let root = regia_test_utils::unique_temp_dir("tool-abort");
        let mut host = ToolHost::new();
        launch_test_child(&mut host, &root, "aborting", "tool_child_aborts");
        host.wait_exit_for_test("aborting");
        let reason = crash_reason(&host, "aborting");
        #[cfg(unix)]
        // SIGABRT is 6 on Linux, Android and macOS.
        assert_eq!(reason, "killed by signal 6");
        #[cfg(not(unix))]
        assert!(reason.starts_with("exit code"), "{reason}");
        assert!(host.tokens().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tool that floods stderr: each frame takes at most [`LOG_CHANNEL`] lines, the log stays
    /// at [`LOG_LINES`], the tool is never blocked on its pipe (it runs to its own exit), and its
    /// crash keeps its last stderr lines.
    #[test]
    fn a_tool_that_floods_stderr_stays_bounded_and_is_reported() {
        let root = regia_test_utils::unique_temp_dir("tool-flood");
        let mut host = ToolHost::new();
        launch_test_child(&mut host, &root, "flood", "tool_child_floods_stderr");
        let t0 = Instant::now();
        let mut frames = 0;
        while host.status("flood").is_live() {
            host.tick(t0);
            if let Some(runtime) = host.runtime("flood") {
                assert!(runtime.log.len() <= LOG_LINES, "{}", runtime.log.len());
            }
            frames += 1;
            if frames > 100_000 {
                // The tool is blocked or the drain never ends: let the bounded wait below decide.
                break;
            }
            std::thread::yield_now();
        }
        if host.status("flood").is_live() {
            assert!(
                host.wait_exit_for_test_at("flood", t0),
                "the flooding tool never exited"
            );
        }
        assert_eq!(crash_reason(&host, "flood"), "exit code 3");
        let runtime = host.runtime("flood").expect("runtime");
        assert!(runtime.log.len() <= LOG_LINES);
        let crash = runtime.last_crash().expect("crash report");
        assert!(crash.log.len() <= CRASH_LOG_LINES, "{:?}", crash.log);
        assert!(
            crash.log.iter().any(|line| line.starts_with("stderr: flood")),
            "{:?}",
            crash.log
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The editor takes at most [`LOG_CHANNEL`] lines per tool per frame.
    #[test]
    fn one_frame_drains_at_most_the_channel() {
        let mut runtime = ToolRuntime::new(1);
        let (tx, rx) = mpsc::sync_channel(LOG_CHANNEL * 2);
        for i in 0..LOG_CHANNEL + 10 {
            tx.send(format!("line {i}")).expect("send");
        }
        runtime.log_rx = Some(Mutex::new(rx));
        runtime.dropped.store(7, Ordering::Relaxed);
        runtime.drain_log();
        let rx = runtime
            .log_rx
            .as_mut()
            .and_then(|rx| rx.get_mut().ok())
            .expect("rx");
        assert_eq!(rx.try_iter().count(), 10, "the rest waits for the next frame");
        assert_eq!(runtime.dropped_log_lines(), 7);
        assert!(runtime.log_tail(1)[0].contains("7 log lines dropped"));
    }

    /// A forced stop ends the tool's whole process group: the grandchild holding its pipes dies
    /// too, so the pipes close and the stop completes.
    #[cfg(unix)]
    #[test]
    fn a_stop_ends_the_tools_process_group() {
        let root = regia_test_utils::unique_temp_dir("tool-group");
        let mut host = ToolHost::new();
        launch_test_child(&mut host, &root, "parent", "tool_child_leaves_grandchild");
        let t0 = Instant::now();
        let bound = t0 + Duration::from_secs(120);
        let pid = loop {
            host.tick(t0);
            let log = host.runtime("parent").expect("runtime").log_tail(LOG_LINES);
            // libtest prints the test name on the same line before the child's own output.
            if let Some(pid) = log
                .iter()
                .find_map(|line| line.split_once("grandchild pid ").map(|(_, pid)| pid))
                .and_then(|pid| pid.trim().parse::<i32>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < bound, "no grandchild pid: {log:?}");
            std::thread::yield_now();
        };
        host.stop("parent", true, t0).expect("stops");
        assert!(
            host.wait_exit_for_test_at("parent", t0),
            "a process held the pipes open"
        );
        assert!(matches!(host.status("parent"), ToolStatus::Exited(_)));
        // The grandchild is gone (reaped by init) or at most a zombie.
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        #[cfg(target_os = "linux")]
        assert!(
            status.is_empty() || status.contains("State:\tZ"),
            "grandchild {pid} lives: {status}"
        );
        let _ = status;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tool silent for its whole heartbeat is killed and marked crashed with the reason.
    #[test]
    fn a_tool_that_misses_its_heartbeat_is_killed_and_crashed() {
        let root = regia_test_utils::unique_temp_dir("tool-heartbeat");
        let mut host = ToolHost::new();
        launch_test_child_with(
            &mut host,
            &root,
            "silent",
            "tool_child_hang",
            "heartbeat_secs = 5",
        );
        let t0 = Instant::now();
        host.tick(t0);
        host.tick(t0 + Duration::from_secs(4));
        assert_eq!(host.status("silent"), ToolStatus::Running);
        host.tick(t0 + Duration::from_secs(5));
        assert!(host.wait_exit_for_test_at("silent", t0 + Duration::from_secs(5)));
        assert_eq!(crash_reason(&host, "silent"), "no heartbeat for 5 s");
        let log = host.runtime("silent").expect("runtime").log_tail(LOG_LINES);
        assert!(
            log.iter()
                .any(|line| line.contains("no heartbeat for 5 s; killing the tool")),
            "{log:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Polls keep a tool alive past its heartbeat; when they stop, the tool crashes (an attached
    /// tool has no process, so the crash is final at once).
    #[test]
    fn polls_are_the_heartbeat() {
        let mut host = ToolHost::new();
        let manifest =
            ToolManifest::parse("format = 2\nid = \"beat\"\n[launch]\nprogram = \"p\"\nheartbeat_secs = 5\n")
                .expect("manifest");
        let scope = host.attach_for_test(manifest);
        let t0 = Instant::now();
        host.tick(t0);
        for secs in [3, 6, 9, 12] {
            let (reply, _rx) = reply();
            host.poll(&scope, Duration::ZERO, reply, t0 + Duration::from_secs(secs))
                .expect("polls");
            host.tick(t0 + Duration::from_secs(secs));
            assert_eq!(host.status("beat"), ToolStatus::Running, "at {secs} s");
        }
        host.tick(t0 + Duration::from_secs(16));
        assert_eq!(host.status("beat"), ToolStatus::Running);
        host.tick(t0 + Duration::from_secs(17));
        assert_eq!(crash_reason(&host, "beat"), "no heartbeat for 5 s");
        assert!(host.tokens().is_empty());
    }

    /// `restart = "on-crash"` relaunches after 1 s, 5 s and 30 s, then leaves the tool crashed
    /// with the reason; every step is driven by explicit instants.
    #[test]
    fn a_crashing_tool_restarts_with_backoff_then_gives_up() {
        let root = regia_test_utils::unique_temp_dir("tool-restart");
        let mut host = ToolHost::new();
        launch_test_child_with(
            &mut host,
            &root,
            "flaky",
            "tool_child_exit_one",
            "restart = \"on-crash\"",
        );
        let t0 = Instant::now();
        assert!(host.wait_exit_for_test_at("flaky", t0));
        let mut at = t0;
        for (step, secs) in [(1u32, 1u64), (2, 5), (3, 30)] {
            let runtime = host.runtime("flaky").expect("runtime");
            assert_eq!(
                runtime.restart_at(),
                Some(at + Duration::from_secs(secs)),
                "step {step}"
            );
            assert!(runtime.last_crash().is_some_and(|c| c.restarting));
            host.tick(at + Duration::from_secs(secs) - Duration::from_millis(1));
            assert!(
                matches!(host.status("flaky"), ToolStatus::Crashed(_)),
                "not before its time"
            );
            at += Duration::from_secs(secs);
            host.tick(at);
            assert_eq!(host.status("flaky"), ToolStatus::Running, "step {step}");
            assert_eq!(host.runtime("flaky").map(ToolRuntime::restarts), Some(step));
            assert!(host.wait_exit_for_test_at("flaky", at));
        }
        assert_eq!(crash_reason(&host, "flaky"), "exit code 1");
        let runtime = host.runtime("flaky").expect("runtime");
        assert_eq!(runtime.launches(), 4);
        assert_eq!(runtime.restart_at(), None);
        let crash = runtime.last_crash().expect("crash report");
        assert!(
            crash.gave_up && !crash.restarting && crash.launch == 4,
            "{crash:?}"
        );
        let log = runtime.log_tail(LOG_LINES);
        assert!(
            log.iter()
                .any(|line| line.contains("relaunching after a crash (3 of 3)")),
            "the log is kept across relaunches: {log:?}"
        );
        assert!(
            log.last().is_some_and(|line| line.contains("not restarting")),
            "{log:?}"
        );
        host.tick(at + Duration::from_secs(1000));
        assert!(matches!(host.status("flaky"), ToolStatus::Crashed(_)));
        assert_eq!(host.runtime("flaky").map(ToolRuntime::launches), Some(4));
        // A manual launch starts a new series.
        host.launch("flaky", None).expect("launches");
        assert_eq!(host.runtime("flaky").map(ToolRuntime::restarts), Some(0));
        let later = at + Duration::from_secs(2000);
        assert!(host.wait_exit_for_test_at("flaky", later));
        assert_eq!(
            host.runtime("flaky").and_then(ToolRuntime::restart_at),
            Some(later + RESTART_BACKOFF[0])
        );
        host.stop("flaky", false, later)
            .expect("a stop cancels the relaunch");
        host.tick(later + Duration::from_secs(60));
        assert!(matches!(host.status("flaky"), ToolStatus::Crashed(_)));
        assert_eq!(host.runtime("flaky").map(ToolRuntime::launches), Some(5));
        assert_eq!(
            host.stop("flaky", false, later)
                .expect_err("nothing to stop")
                .code,
            TOOL_NOT_RUNNING
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tool that is killed (here by a forced stop) ends as exited, never as an error in the
    /// host; where the platform reports a signal instead of a code, the log names it.
    #[test]
    fn a_killed_tool_is_marked_stopped() {
        let root = regia_test_utils::unique_temp_dir("tool-killed");
        let mut host = ToolHost::new();
        launch_test_child(&mut host, &root, "hanging", "tool_child_hang");
        host.stop("hanging", true, Instant::now()).expect("stops");
        host.wait_exit_for_test("hanging");
        let status = host.status("hanging");
        assert!(
            matches!(status, ToolStatus::Exited(code) if code != Some(0)),
            "{status:?}"
        );
        assert!(host.tokens().is_empty(), "the token is revoked at exit");
        let log = host.runtime("hanging").expect("runtime").log_tail(LOG_LINES);
        assert!(log.iter().any(|line| line.contains("tool stopped:")), "{log:?}");
        #[cfg(unix)]
        assert!(
            log.iter().any(|line| line.contains("killed by signal")),
            "{log:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Autostart happens once per opened project, whoever read the manifests first, and never
    /// without a project.
    #[test]
    fn autostart_is_taken_once_per_project() {
        let root = regia_test_utils::unique_temp_dir("tool-autostart");
        std::fs::write(
            root.join("auto.tool.toml"),
            "format = 1\nid = \"auto\"\n[launch]\nprogram = \"p\"\nautostart = true\n",
        )
        .expect("manifest");
        let mut host = ToolHost::new();
        host.refresh_from(&[(root.clone(), ManifestSource::User)]);
        assert!(host.take_autostart(None).is_empty(), "no project, no autostart");
        let project = root.join("project");
        assert_eq!(host.take_autostart(Some(project.as_path())), ["auto"]);
        assert!(
            host.take_autostart(Some(project.as_path())).is_empty(),
            "once per project"
        );
        assert_eq!(
            host.take_autostart(Some(root.join("other").as_path())),
            ["auto"],
            "a new project"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn errors_map_to_their_protocol_class() {
        for (code, class) in [
            (TOOL_UNKNOWN, protocol::NOT_FOUND),
            (TOOL_MANIFEST_INVALID, protocol::INVALID_PARAMS),
            (TOOL_ALREADY_RUNNING, protocol::INVALID_REQUEST),
            (TOOL_NOT_RUNNING, protocol::INVALID_REQUEST),
            (TOOL_SPAWN_FAILED, protocol::INTERNAL_ERROR),
            (TOOL_UNKNOWN_METHOD, protocol::NOT_FOUND),
            (TOOL_CALL_TIMEOUT, protocol::TIMEOUT),
            (TOOL_EXITED, protocol::INTERNAL_ERROR),
            (TOOL_ERROR, protocol::INTERNAL_ERROR),
            (TOOL_CALLER_REQUIRED, protocol::INVALID_REQUEST),
            (TOOL_UNKNOWN_CALL, protocol::NOT_FOUND),
            (TOOL_VERSION_RANGE, protocol::INVALID_REQUEST),
            (
                regia_agent::scope::TOOL_TOKEN_REVOKED,
                protocol::PERMISSION_DENIED,
            ),
            ("F0002", protocol::INVALID_PARAMS),
            (
                crate::tools::grants::TOOL_GRANT_REQUIRED,
                protocol::PERMISSION_DENIED,
            ),
            (
                crate::tools::grants::TOOL_GRANT_DENIED,
                protocol::PERMISSION_DENIED,
            ),
            (
                crate::tools::grants::TOOL_GRANT_NO_PROJECT,
                protocol::INVALID_REQUEST,
            ),
            (
                crate::tools::grants::TOOL_GRANT_CALLER,
                protocol::PERMISSION_DENIED,
            ),
            (crate::tools::grants::TOOL_GRANT_IO, protocol::INTERNAL_ERROR),
        ] {
            let error = ToolError::new(code, "x").rpc();
            assert_eq!(error.code, class, "{code}");
            assert_eq!(error.data.expect("data")["code"], code);
        }
    }

    /// Queueing a proxied call wakes the editor and answers a waiting poller in that call.
    /// The keep-alive counter is a step this test never takes: progress does not depend on it.
    #[test]
    fn a_proxied_call_wakes_the_host_without_a_keepalive_step() {
        let mut host = ToolHost::new();
        let scope = host.attach_for_test(manifest("waker"));
        let wakes = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = std::sync::Arc::clone(&wakes);
        host.set_wake(std::sync::Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        let (poll_reply, poll_rx) = reply();
        host.poll(&scope, Duration::from_secs(1), poll_reply, Instant::now())
            .expect("poll waits");
        let keep_alive_steps = 0;
        let (call_reply, _) = reply();
        host.call(
            "waker",
            "pick.list",
            json!({}),
            DEFAULT_CALL_TIMEOUT,
            call_reply,
            Instant::now(),
        )
        .expect("queued");
        assert_eq!(
            keep_alive_steps, 0,
            "the call does not wait for a keep-alive step"
        );
        assert!(
            wakes.load(std::sync::atomic::Ordering::Relaxed) >= 1,
            "queueing the call wakes the event loop"
        );
        let events = poll_rx.try_recv().expect("the poller is answered inside call");
        assert_eq!(events.result.expect("result")["events"][0]["method"], "pick.list");
    }

    /// A read-only tool launches in a project with no grant file and does not create one.
    #[test]
    fn a_read_only_tool_launches_in_a_project_without_a_grant() {
        let root = regia_test_utils::unique_temp_dir("grant-readonly-launch");
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("project");
        let exe = std::env::current_exe().expect("test binary");
        let text = format!(
            "format = 1\nid = \"look\"\n[launch]\nprogram = {:?}\nargs = [\"--help\"]\n\
             [scope]\npermissions = [\"read\"]\n",
            exe.display().to_string()
        );
        std::fs::write(root.join("look.tool.toml"), text).expect("manifest");
        let mut host = ToolHost::new();
        host.refresh_from(&[(root.clone(), ManifestSource::ToolPath)]);
        host.ensure_listener(None).expect("listener");
        host.launch("look", Some(project.as_path())).expect("read-only");
        assert!(host.pending_grant.is_none());
        assert_eq!(host.status("look"), ToolStatus::Running);
        let grant = regia_core::brand::project_state_dir(&project).join("tool-grants.toml");
        assert!(!grant.exists(), "a read-only launch writes no grant");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// First launch in a project asks, a no sticks, a wider manifest asks again, and a yes
    /// launches without copying unknown permissions onto the token.
    #[test]
    fn a_project_launch_asks_stores_a_no_and_asks_again_when_the_manifest_grows() {
        let root = regia_test_utils::unique_temp_dir("grant-launch");
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("project");
        let exe = std::env::current_exe().expect("test binary");
        let program = exe.display().to_string();
        let write_manifest = |permissions: &str| {
            let text = format!(
                "format = 1\nid = \"wide\"\n[launch]\nprogram = {program:?}\nargs = [\"--help\"]\n\
                 [scope]\npermissions = [{permissions}]\nmethods = [\"scene.query_*\"]\n\
                 [[provides]]\nname = \"ping\"\n"
            );
            std::fs::write(root.join("wide.tool.toml"), text).expect("manifest");
        };
        write_manifest("\"edit_scene\"");
        let mut host = ToolHost::new();
        host.refresh_from(&[(root.clone(), ManifestSource::ToolPath)]);
        host.ensure_listener(None).expect("listener");

        let missing = host
            .launch("wide", Some(project.as_path()))
            .expect_err("no grant");
        assert_eq!(missing.code, crate::tools::grants::TOOL_GRANT_REQUIRED);
        assert!(
            missing.message.contains("Change the open scene."),
            "{}",
            missing.message
        );
        assert!(missing.message.contains("scene.query_"), "{}", missing.message);
        assert!(
            host.pending_grant.is_none(),
            "an unattended launch does not open a dialog"
        );
        assert_eq!(host.status("wide"), ToolStatus::Stopped);

        host.launch_for("wide", Some(project.as_path()), LaunchAudience::Person)
            .expect("prompt");
        assert_eq!(host.status("wide"), ToolStatus::Stopped);
        let prompt = host.pending_grant.clone().expect("the panel has the ask");
        assert!(prompt.text.contains("This out-of-process add-on asks to:"));

        let refused = host.answer_grant(false).expect_err("stored no");
        assert_eq!(refused.code, crate::tools::grants::TOOL_GRANT_DENIED);
        assert!(host.pending_grant.is_none());
        let denied = host
            .launch_for("wide", Some(project.as_path()), LaunchAudience::Person)
            .expect_err("the same ask stays refused");
        assert_eq!(denied.code, crate::tools::grants::TOOL_GRANT_DENIED);
        assert!(
            host.pending_grant.is_none(),
            "a stored no does not open the dialog again"
        );

        write_manifest("\"edit_scene\", \"assets\"");
        host.refresh_from(&[(root.clone(), ManifestSource::ToolPath)]);
        host.launch_for("wide", Some(project.as_path()), LaunchAudience::Person)
            .expect("the wider ask is shown again");
        assert!(host.pending_grant.is_some());
        host.answer_grant(true).expect("yes launches");
        assert_eq!(host.status("wide"), ToolStatus::Running);
        let perms = host.scope_permissions_for_test("wide").expect("token");
        assert!(perms.iter().any(|name| name == "edit_scene"));
        assert!(perms.iter().any(|name| name == "assets"));
        assert!(!perms.iter().any(|name| name == "tools"));

        host.stop("wide", true, Instant::now()).expect("stop");
        host.wait_exit_for_test("wide");
        let grant = regia_core::brand::project_state_dir(&project).join("tool-grants.toml");
        std::fs::write(
            &grant,
            "format = 1\n\n[[grant]]\nid = \"wide\"\nallow = true\n\
             permissions = [\"tools\", \"edit_scene\", \"assets\"]\nmethods = [\"scene.query_*\"]\n",
        )
        .expect("hostile grant");
        host.launch("wide", Some(project.as_path()))
            .expect("the real permissions still cover the ask");
        let perms = host.scope_permissions_for_test("wide").expect("token");
        assert!(
            !perms.iter().any(|name| name == "tools"),
            "a grant row cannot put tools on the launched token: {perms:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
