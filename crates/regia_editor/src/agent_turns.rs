// SPDX-License-Identifier: MPL-2.0
//! Agent turns, child capability negotiation (`accepts`), and turn undo/retry
//! (`docs/specs/146-agent-workflow-addenda.md` § 2.3, ADR-16448).
//!
//! A hosted session opens a turn whenever the editor delivers a user message or approves a plan,
//! and closes it on `{"kind":"turn_end"}`, a `question`, a new `plan`, child exit, or Stop.
//! Every undo entry created during a turn carries the session and turn ids on its
//! [`HistoryAuthor`] without merging the entries together. Stopping mid-turn keeps the entries
//! and marks the turn [`TurnState::Interrupted`] so the user can review or undo it explicitly.
//!
//! External (non-hosted) clients open and close turns themselves with `editor.agent_turn`.

use std::collections::{BTreeMap, BTreeSet};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::command::{HistoryEntry, UndoStack};
use crate::history_author::{HistoryAuthor, HistoryAuthorKind, now_unix_ms};
use crate::viewport_agent::Handler;

/// Maximum capability names a child `accepts` line may declare (spec 146 § 1).
pub const MAX_ACCEPTED_KINDS: usize = 32;
/// Maximum byte length of one capability name in an `accepts` line (spec 146 § 1).
pub const MAX_KIND_NAME_BYTES: usize = 32;
/// Maximum byte length of an external `editor.agent_turn` label.
pub const MAX_TURN_LABEL_BYTES: usize = 128;
/// Maximum turn records retained per session in memory.
pub const MAX_TURNS_PER_SESSION: usize = 128;

/// Lifecycle state of one agent turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    /// Currently accepting edits from the session or client.
    Open,
    /// Ended cleanly (`turn_end`, `question`, new `plan`, or `editor.agent_turn end`).
    Closed,
    /// Ended when the session stopped, exited, or faulted while the turn was still open.
    Interrupted,
}

/// One recorded agent turn: prompt, lifecycle state, timestamps, and undo entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    /// Monotonic turn id (1, 2, ...), local to its hosted session or external client scope.
    pub id: u64,
    /// Hosted session id (`0` for external `editor.agent_turn` turns).
    pub session: u64,
    /// User message or plan label that opened this turn.
    pub prompt: String,
    /// Lifecycle state of the turn.
    pub state: TurnState,
    /// When the turn opened, UTC Unix milliseconds.
    pub started_unix_ms: u64,
    /// When the turn closed or was interrupted, UTC Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_unix_ms: Option<u64>,
    /// First undo entry id recorded in this turn, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_entry: Option<u64>,
    /// All undo entry ids recorded in this turn, in creation order.
    #[serde(default)]
    pub entries: Vec<u64>,
}

impl TurnRecord {
    /// JSON summary exposed inside session snapshots and turn responses.
    #[must_use]
    pub fn snapshot(&self, applied_entries: &BTreeSet<u64>) -> Value {
        let applied_count = self
            .entries
            .iter()
            .filter(|id| applied_entries.contains(id))
            .count();
        json!({
            "id": self.id,
            "prompt": self.prompt,
            "state": self.state,
            "interrupted": self.state == TurnState::Interrupted,
            "started_unix_ms": self.started_unix_ms,
            "ended_unix_ms": self.ended_unix_ms,
            "first_entry": self.first_entry,
            "entry_count": self.entries.len(),
            "applied_entry_count": applied_count,
            "undoable": applied_count > 0,
        })
    }
}

#[derive(Debug, Default)]
struct HostedSessionTurns {
    next_turn: u64,
    current: Option<u64>,
    turns: Vec<TurnRecord>,
    accepted_kinds: BTreeSet<String>,
}

impl HostedSessionTurns {
    fn open_turn(&mut self, session_id: u64, prompt: String) -> u64 {
        let now = now_unix_ms();
        if let Some(open_id) = self.current.take()
            && let Some(prev) = self.turns.iter_mut().find(|t| t.id == open_id)
            && prev.state == TurnState::Open
        {
            prev.state = TurnState::Closed;
            prev.ended_unix_ms = Some(now);
        }
        self.next_turn = self.next_turn.saturating_add(1);
        let id = self.next_turn;
        self.turns.push(TurnRecord {
            id,
            session: session_id,
            prompt,
            state: TurnState::Open,
            started_unix_ms: now,
            ended_unix_ms: None,
            first_entry: None,
            entries: Vec::new(),
        });
        while self.turns.len() > MAX_TURNS_PER_SESSION {
            self.turns.remove(0);
        }
        self.current = Some(id);
        id
    }

    fn close_turn(&mut self, interrupted: bool) {
        let Some(open_id) = self.current.take() else {
            return;
        };
        if let Some(turn) = self.turns.iter_mut().find(|t| t.id == open_id)
            && turn.state == TurnState::Open
        {
            turn.state = if interrupted {
                TurnState::Interrupted
            } else {
                TurnState::Closed
            };
            turn.ended_unix_ms = Some(now_unix_ms());
        }
    }

    fn note_entry(&mut self, turn_id: u64, entry_id: u64) {
        if let Some(turn) = self.turns.iter_mut().find(|t| t.id == turn_id) {
            if turn.first_entry.is_none() {
                turn.first_entry = Some(entry_id);
            }
            if !turn.entries.contains(&entry_id) {
                turn.entries.push(entry_id);
            }
        }
    }
}

/// Session-local turn book for hosted agent sessions and external `editor.agent_turn` clients.
///
/// Consumers such as viewport agent presence read [`current_turn`](Self::current_turn),
/// [`session_turns`](Self::session_turns), [`current_turn_entries`](Self::current_turn_entries),
/// [`session_entries`](Self::session_entries), and [`entry_turn`](Self::entry_turn).
#[derive(Resource, Default, Debug)]
pub struct AgentTurnBook {
    sessions: BTreeMap<u64, HostedSessionTurns>,
    next_external_turn: u64,
    external_open: Option<TurnRecord>,
    external_history: Vec<TurnRecord>,
}

impl AgentTurnBook {
    /// Currently open turn id for hosted session `session_id`, if any.
    #[must_use]
    pub fn current_turn(&self, session_id: u64) -> Option<u64> {
        self.sessions.get(&session_id).and_then(|s| s.current)
    }

    /// Recorded turns for hosted session `session_id`, oldest first.
    #[must_use]
    pub fn session_turns(&self, session_id: u64) -> &[TurnRecord] {
        self.sessions.get(&session_id).map_or(&[], |s| s.turns.as_slice())
    }

    /// One recorded turn of hosted session `session_id`.
    #[must_use]
    pub fn turn(&self, session_id: u64, turn_id: u64) -> Option<&TurnRecord> {
        self.sessions
            .get(&session_id)
            .and_then(|s| s.turns.iter().find(|t| t.id == turn_id))
    }

    /// Latest recorded turn (open, closed, or interrupted) of hosted session `session_id`.
    #[must_use]
    pub fn latest_turn(&self, session_id: u64) -> Option<&TurnRecord> {
        self.sessions.get(&session_id).and_then(|s| s.turns.last())
    }

    /// Whether hosted session `session_id` announced `kind` in an `accepts` line.
    #[must_use]
    pub fn accepts(&self, session_id: u64, kind: &str) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|s| s.accepted_kinds.contains(kind))
    }

    /// Sorted list of editor → child kinds hosted session `session_id` accepts.
    #[must_use]
    pub fn accepted_kinds(&self, session_id: u64) -> Vec<String> {
        self.sessions
            .get(&session_id)
            .map(|s| s.accepted_kinds.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Undo entry ids recorded in the currently open turn of `session_id` (empty when closed).
    #[must_use]
    pub fn current_turn_entries(&self, session_id: u64) -> &[u64] {
        self.sessions
            .get(&session_id)
            .and_then(|s| s.current.and_then(|id| s.turns.iter().find(|t| t.id == id)))
            .map_or(&[], |t| t.entries.as_slice())
    }

    /// Every undo entry id recorded across all retained turns of hosted session `session_id`.
    #[must_use]
    pub fn session_entries(&self, session_id: u64) -> Vec<u64> {
        self.sessions
            .get(&session_id)
            .map(|s| s.turns.iter().flat_map(|t| t.entries.iter().copied()).collect())
            .unwrap_or_default()
    }

    /// Maps an undo entry id back to `(session_id, turn_id)` when it belongs to a hosted turn.
    #[must_use]
    pub fn entry_turn(&self, entry_id: u64) -> Option<(u64, u64)> {
        for (&session_id, session) in &self.sessions {
            for turn in &session.turns {
                if turn.entries.contains(&entry_id) {
                    return Some((session_id, turn.id));
                }
            }
        }
        None
    }

    /// Currently open external (`editor.agent_turn`) turn id, if any.
    #[must_use]
    pub fn external_current_turn(&self) -> Option<u64> {
        self.external_open.as_ref().map(|t| t.id)
    }

    /// Currently open external (`editor.agent_turn`) turn record, if any.
    #[must_use]
    pub fn external_open_record(&self) -> Option<&TurnRecord> {
        self.external_open.as_ref()
    }

    /// Closed external (`editor.agent_turn`) turn history, oldest first.
    #[must_use]
    pub fn external_turns(&self) -> &[TurnRecord] {
        &self.external_history
    }

    fn note_entry(&mut self, author: &HistoryAuthor, entry_id: u64) {
        if author.kind != HistoryAuthorKind::Agent {
            return;
        }
        let Some(turn_id) = author.turn else {
            return;
        };
        if let Some(session_id) = author.session {
            self.sessions
                .entry(session_id)
                .or_default()
                .note_entry(turn_id, entry_id);
        } else if let Some(open) = &mut self.external_open
            && open.id == turn_id
        {
            if open.first_entry.is_none() {
                open.first_entry = Some(entry_id);
            }
            if !open.entries.contains(&entry_id) {
                open.entries.push(entry_id);
            }
        }
    }
}

/// Validates a child `{"kind":"accepts","kinds":[...]}` payload (spec 146 § 1).
#[must_use]
pub(crate) fn validate_accepted_kinds(kinds: &[String]) -> bool {
    kinds.len() <= MAX_ACCEPTED_KINDS
        && kinds.iter().all(|name| {
            !name.is_empty()
                && name.len() <= MAX_KIND_NAME_BYTES
                && name.bytes().all(|b| b.is_ascii_graphic())
        })
}

/// Records the validated `accepts` capability set for hosted session `session_id`.
pub(crate) fn set_accepted_kinds(world: &mut World, session_id: u64, kinds: Vec<String>) {
    let mut book = world.get_resource_or_insert_with(AgentTurnBook::default);
    let session = book.sessions.entry(session_id).or_default();
    session.accepted_kinds = kinds.into_iter().collect();
}

/// Opens a new monotonic turn on hosted session `session_id` and returns its id.
pub(crate) fn begin_hosted_turn(world: &mut World, session_id: u64, prompt: &str) -> u64 {
    let mut book = world.get_resource_or_insert_with(AgentTurnBook::default);
    book.sessions
        .entry(session_id)
        .or_default()
        .open_turn(session_id, prompt.to_string())
}

/// Closes the currently open turn of hosted session `session_id`.
pub(crate) fn close_hosted_turn(world: &mut World, session_id: u64, interrupted: bool) {
    if let Some(mut book) = world.get_resource_mut::<AgentTurnBook>()
        && let Some(session) = book.sessions.get_mut(&session_id)
    {
        session.close_turn(interrupted);
    }
}

/// Currently open turn id for hosted session `session_id`.
#[must_use]
pub(crate) fn current_hosted_turn(world: &World, session_id: u64) -> Option<u64> {
    world
        .get_resource::<AgentTurnBook>()
        .and_then(|book| book.current_turn(session_id))
}

/// Whether hosted session `session_id` announced `kind` in `accepts`.
#[must_use]
pub(crate) fn hosted_accepts(world: &World, session_id: u64, kind: &str) -> bool {
    world
        .get_resource::<AgentTurnBook>()
        .is_some_and(|book| book.accepts(session_id, kind))
}

/// Drops retained turn records for an evicted session id.
pub(crate) fn remove_session(world: &mut World, session_id: u64) {
    if let Some(mut book) = world.get_resource_mut::<AgentTurnBook>() {
        book.sessions.remove(&session_id);
    }
}

/// Turn fields merged into a hosted session snapshot (`current_turn`, `turns`, `accepted_kinds`).
pub(crate) fn enrich_session_snapshot(world: &World, session_id: u64, snapshot: &mut Value) {
    let applied: BTreeSet<u64> = world
        .get_resource::<UndoStack>()
        .map(|stack| {
            stack
                .history()
                .into_iter()
                .filter(|entry| entry.applied)
                .map(|entry| entry.entry)
                .collect()
        })
        .unwrap_or_default();
    let (current_turn, turns, accepted_kinds) = match world.get_resource::<AgentTurnBook>() {
        Some(book) => {
            let turns: Vec<Value> = book
                .session_turns(session_id)
                .iter()
                .map(|t| t.snapshot(&applied))
                .collect();
            (
                book.current_turn(session_id),
                turns,
                book.accepted_kinds(session_id),
            )
        }
        None => (None, Vec::new(), Vec::new()),
    };
    if let Some(map) = snapshot.as_object_mut() {
        map.insert("current_turn".into(), json!(current_turn));
        map.insert("turns".into(), json!(turns));
        map.insert("accepted_kinds".into(), json!(accepted_kinds));
    }
}

/// Active hosted agent scope for the duration of one `process_hosted_request` call.
///
/// `regia_agent::process_hosted_request` clears `AgentCaller` because hosted sessions are not
/// manifest tools; this resource preserves the hosted session identity for author attribution and
/// owner-only guards.
#[derive(Resource, Clone, Debug)]
pub(crate) struct ActiveHostedCaller(pub std::sync::Arc<regia_agent::scope::ToolScope>);

/// Returns `true` when the currently executing request comes from a hosted agent session or a
/// scoped out-of-process tool.
#[must_use]
pub(crate) fn is_hosted_or_scoped_caller(world: &World) -> bool {
    regia_agent::scope::current_caller(world).is_some() || world.contains_resource::<ActiveHostedCaller>()
}

/// Resolves the [`HistoryAuthor`] for the currently executing agent-protocol request.
#[must_use]
pub(crate) fn resolve_request_author(world: &World) -> HistoryAuthor {
    if let Some(hosted) = world.get_resource::<ActiveHostedCaller>() {
        let scope = &hosted.0;
        let name = scope.tool.strip_prefix("hosted-agent:").unwrap_or(&scope.tool);
        let turn = current_hosted_turn(world, scope.id);
        return HistoryAuthor::agent(Some(name.to_string()), Some(scope.id), turn);
    }
    if let Some(scope) = regia_agent::scope::current_caller(world) {
        if let Some(name) = scope.tool.strip_prefix("hosted-agent:") {
            let turn = current_hosted_turn(world, scope.id);
            return HistoryAuthor::agent(Some(name.to_string()), Some(scope.id), turn);
        }
        return HistoryAuthor::tool(scope.tool.clone());
    }
    let (client, turn) = match world
        .get_resource::<AgentTurnBook>()
        .and_then(AgentTurnBook::external_open_record)
    {
        Some(open) => (Some(open.prompt.clone()), Some(open.id)),
        None => (Some("agent".to_string()), None),
    };
    HistoryAuthor::agent(client, None, turn)
}

/// Records the undo entry created by the just-finished request into its active turn, if any.
pub(crate) fn note_request_entry(world: &mut World) {
    let entry_and_author = world.get_resource::<UndoStack>().and_then(|stack| {
        let entry_id = stack.audit_entry_id()?;
        let author = stack.entry_author(entry_id)?.clone();
        Some((entry_id, author))
    });
    if let Some((entry_id, author)) = entry_and_author {
        world
            .get_resource_or_insert_with(AgentTurnBook::default)
            .note_entry(&author, entry_id);
    }
}

fn turn_error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "See book/agents/agent-panel.md")
}

fn turn_not_found_error(message: impl Into<String>) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "turn_not_found",
        message,
        "Inspect session turns via editor.agent_sessions { action: \"list\" }",
    )
}

/// Finds the first applied undo entry of `(session_id, turn_id)` and checks whether any later
/// applied entry belongs to another actor or turn.
struct TurnUndoPlan {
    target_boundary: usize,
    first_entry: u64,
    undone_count: usize,
    later_other_count: usize,
}

fn plan_turn_undo(history: &[HistoryEntry], turn: &TurnRecord, session_id: u64) -> Option<TurnUndoPlan> {
    let applied: Vec<&HistoryEntry> = history.iter().filter(|e| e.applied).collect();
    let first_pos = applied.iter().position(|entry| {
        entry.author.is_hosted_turn(session_id, turn.id) || turn.entries.contains(&entry.entry)
    })?;
    let first = applied[first_pos];
    let later_other_count = applied[first_pos + 1..]
        .iter()
        .filter(|entry| {
            !entry.author.is_hosted_turn(session_id, turn.id) && !turn.entries.contains(&entry.entry)
        })
        .count();
    Some(TurnUndoPlan {
        target_boundary: first.index - 1,
        first_entry: first.entry,
        undone_count: applied.len() - first_pos,
        later_other_count,
    })
}

fn resolve_target_turn(world: &World, session_id: u64, params: &Value) -> Result<TurnRecord, RpcError> {
    let requested = match params.get("turn") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| turn_error("turn_not_found", "`turn` must be a turn id"))?,
        ),
    };
    let book = world
        .get_resource::<AgentTurnBook>()
        .ok_or_else(|| turn_not_found_error(format!("session {session_id} has no recorded turns")))?;
    match requested {
        Some(turn_id) => book
            .turn(session_id, turn_id)
            .cloned()
            .ok_or_else(|| turn_not_found_error(format!("no turn {turn_id} in session {session_id}"))),
        None => book
            .latest_turn(session_id)
            .cloned()
            .ok_or_else(|| turn_not_found_error(format!("session {session_id} has no recorded turns"))),
    }
}

fn parse_force(params: &Value) -> Result<bool, RpcError> {
    match params.get("force") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(force)) => Ok(*force),
        Some(_) => Err(RpcError::wrong_type("force", "a boolean")),
    }
}

/// Runs the undo step of `undo_turn` (and the undo half of `retry_turn`).
/// When `allow_no_edits` is true (used by `retry_turn`), a turn with zero edits succeeds with
/// `undone_entries = 0` so the prompt can still be resent.
fn perform_turn_undo(
    world: &mut World,
    session_id: u64,
    turn: &TurnRecord,
    force: bool,
    allow_no_edits: bool,
) -> Result<(usize, Option<u64>), RpcError> {
    if world
        .get_resource::<UndoStack>()
        .is_some_and(|stack| stack.transaction_label().is_some())
    {
        return Err(crate::undo_agent::history_error(
            crate::command::HistoryError::Active,
        ));
    }
    let history = world.get_resource_or_insert_with(UndoStack::new).history();
    let Some(plan) = plan_turn_undo(&history, turn, session_id) else {
        if allow_no_edits && turn.entries.is_empty() {
            return Ok((0, None));
        }
        return Err(turn_error(
            "turn_not_undoable",
            format!("Turn {} has no applied edits left on the undo stack", turn.id),
        ));
    };
    if plan.later_other_count > 0 && !force {
        let mut err = turn_error(
            "turn_not_undoable",
            format!(
                "Later edits by you or another session ({} entries) would be undone too; pass force: true to undo them as well",
                plan.later_other_count
            ),
        );
        if let Some(data) = &mut err.data {
            data["later_entries"] = json!(plan.later_other_count);
            data["turn"] = json!(turn.id);
        }
        return Err(err);
    }
    crate::command::jump_world(world, plan.target_boundary).map_err(crate::undo_agent::history_error)?;
    Ok((plan.undone_count, Some(plan.first_entry)))
}

/// `editor.agent_sessions { action: "undo_turn", session, turn?, force? }` (owner-only).
pub(crate) fn undo_turn(world: &mut World, session_id: u64, params: &Value) -> Result<Value, RpcError> {
    if !crate::agent_sessions::session_exists(world, session_id) {
        return Err(turn_error("session_not_found", "No such agent session"));
    }
    let force = parse_force(params)?;
    let turn = resolve_target_turn(world, session_id, params)?;
    let (undone_entries, first_entry) = perform_turn_undo(world, session_id, &turn, force, false)?;
    if turn.state == TurnState::Open {
        close_hosted_turn(world, session_id, false);
    }
    crate::agent_sessions::record_system_note(
        world,
        session_id,
        &format!("Undid turn {} ({undone_entries} undo entries)", turn.id),
    );
    let mut snapshot = crate::agent_sessions::session_snapshot(world, session_id)
        .ok_or_else(|| turn_error("session_not_found", "No such agent session"))?;
    if let Some(map) = snapshot.as_object_mut() {
        map.insert("undone_turn".into(), json!(turn.id));
        map.insert("undone_entries".into(), json!(undone_entries));
        map.insert("first_entry".into(), json!(first_entry));
    }
    Ok(snapshot)
}

/// `editor.agent_sessions { action: "retry_turn", session, turn?, text?, force? }` (owner-only).
pub(crate) fn retry_turn(world: &mut World, session_id: u64, params: &Value) -> Result<Value, RpcError> {
    if !crate::agent_sessions::session_exists(world, session_id) {
        return Err(turn_error("session_not_found", "No such agent session"));
    }
    if !crate::agent_sessions::session_running(world, session_id) {
        return Err(turn_error("session_stopped", "The agent is stopped"));
    }
    let force = parse_force(params)?;
    let turn = resolve_target_turn(world, session_id, params)?;
    let prompt = match params.get("text") {
        None | Some(Value::Null) => turn.prompt.clone(),
        Some(value) => value
            .as_str()
            .filter(|t| !t.trim().is_empty() && t.len() <= 8192)
            .map(str::to_string)
            .ok_or_else(|| turn_error("session_bad_message", "text must hold 1..8192 bytes"))?,
    };
    if prompt.trim().is_empty() || prompt.len() > 8192 {
        return Err(turn_error(
            "session_bad_message",
            "Turn prompt is empty or exceeds 8192 bytes",
        ));
    }
    let (undone_entries, _) = perform_turn_undo(world, session_id, &turn, force, true)?;
    let retry_of = hosted_accepts(world, session_id, "retry").then_some(turn.id);
    let new_turn = begin_hosted_turn(world, session_id, &prompt);
    if let Err(err) =
        crate::agent_sessions::send_retry_message(world, session_id, &prompt, new_turn, retry_of)
    {
        close_hosted_turn(world, session_id, true);
        return Err(err);
    }
    let mut snapshot = crate::agent_sessions::session_snapshot(world, session_id)
        .ok_or_else(|| turn_error("session_not_found", "No such agent session"))?;
    if let Some(map) = snapshot.as_object_mut() {
        map.insert("retried_turn".into(), json!(turn.id));
        map.insert("new_turn".into(), json!(new_turn));
        map.insert("undone_entries".into(), json!(undone_entries));
        map.insert("sent_retry_of".into(), json!(retry_of.is_some()));
    }
    Ok(snapshot)
}

/// `editor.agent_turn { action: "begin" | "end", label? }`.
fn editor_agent_turn(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| turn_error("turn_bad_action", "`action` must be \"begin\" or \"end\""))?;
    match action {
        "begin" => {
            let label = match params.get("label") {
                None | Some(Value::Null) => "Agent turn".to_string(),
                Some(Value::String(text))
                    if !text.trim().is_empty()
                        && text.len() <= MAX_TURN_LABEL_BYTES
                        && !text.chars().any(char::is_control) =>
                {
                    text.clone()
                }
                Some(_) => {
                    return Err(RpcError::invalid_params(
                        "`label` must be 1..=128 non-control bytes",
                    ));
                }
            };
            let mut book = world.get_resource_or_insert_with(AgentTurnBook::default);
            if let Some(open) = &book.external_open {
                return Err(turn_error(
                    "turn_open",
                    format!("Agent turn {} is already open; end it first", open.id),
                ));
            }
            book.next_external_turn = book.next_external_turn.saturating_add(1);
            let id = book.next_external_turn;
            let started_unix_ms = now_unix_ms();
            book.external_open = Some(TurnRecord {
                id,
                session: 0,
                prompt: label.clone(),
                state: TurnState::Open,
                started_unix_ms,
                ended_unix_ms: None,
                first_entry: None,
                entries: Vec::new(),
            });
            Ok(json!({
                "turn": id,
                "state": "open",
                "label": label,
                "started_unix_ms": started_unix_ms,
            }))
        }
        "end" => {
            let mut book = world.get_resource_or_insert_with(AgentTurnBook::default);
            let Some(mut open) = book.external_open.take() else {
                return Err(turn_not_found_error("No external agent turn is open"));
            };
            open.state = TurnState::Closed;
            open.ended_unix_ms = Some(now_unix_ms());
            let result = json!({
                "turn": open.id,
                "state": "closed",
                "label": open.prompt,
                "first_entry": open.first_entry,
                "entries": open.entries,
                "started_unix_ms": open.started_unix_ms,
                "ended_unix_ms": open.ended_unix_ms,
            });
            book.external_history.push(open);
            while book.external_history.len() > MAX_TURNS_PER_SESSION {
                book.external_history.remove(0);
            }
            Ok(result)
        }
        _ => Err(turn_error(
            "turn_bad_action",
            "`action` must be \"begin\" or \"end\"",
        )),
    }
}

/// Registers `editor.agent_turn`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.agent_turn",
            tool: "editor_agent_turn",
            description: "Open or close an external agent turn so subsequent undo entries carry the turn id without merging into one entry. Refuses turn_open if a turn is already open, or turn_not_found on end with no open turn.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: true,
                    description: "\"begin\" or \"end\".",
                },
                ParamSchema {
                    name: "label",
                    kind: "string",
                    required: false,
                    description: "Optional human-readable label for begin (1..=128 bytes).",
                },
            ],
            result: "{ turn, state, label, started_unix_ms, ended_unix_ms?, first_entry?, entries? }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_agent_turn as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_sessions::{AgentSessions, Mode, agent_sessions, tick};
    use crate::command::EditorCommand as _;
    use crate::editor_prefs::{EditorPreferences, PrefValue};
    use crate::selection::Selection;
    use regia_agent::protocol::{Request, Response};
    use regia_agent::scope::ToolTokens;
    use regia_app::prelude::*;
    use std::io::{BufRead, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    const HANG_GUARD: Duration = Duration::from_secs(90);

    struct TurnHarness {
        app: App,
        events: mpsc::Receiver<()>,
        root: PathBuf,
    }

    impl TurnHarness {
        fn new() -> Self {
            let root = regia_test_utils::unique_drive_project("agent-turns");
            std::fs::create_dir_all(&root).expect("project dir");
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
            let open = crate::level_io::new_level(app.world_mut());
            app.world_mut().insert_resource(open);
            let mut permissions = regia_agent::AgentPermissions::default();
            permissions.config.permissions.insert("tools".into());
            permissions.config.permissions.insert("edit_scene".into());
            permissions.config.permissions.insert("assets".into());
            permissions.config.permissions.insert("play".into());
            permissions.config.rate_limit_per_second = 10_000;
            app.insert_resource(permissions);
            crate::agent_ext::install(app.world_mut());
            let (tx, events) = mpsc::channel();
            app.insert_resource(AgentSessions::with_wake_for_test(Arc::new(move || {
                let _ = tx.send(());
            })));
            let mut prefs = EditorPreferences::default();
            let executable = std::env::current_exe().expect("test binary");
            prefs
                .set(
                    "agents.commands",
                    &PrefValue::Text(
                        json!([{
                            "name": "TurnFixture",
                            "command": [
                                executable,
                                "--exact",
                                "agent_turns::tests::turn_fixture_agent",
                                "--ignored",
                                "--nocapture",
                                "--test-threads=1"
                            ]
                        }])
                        .to_string(),
                    ),
                )
                .expect("set agents.commands");
            app.insert_resource(prefs);
            Self { app, events, root }
        }

        fn call(&mut self, method: &str, params: Value) -> Response {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (reply, answer) = crossbeam_channel::bounded(1);
            tx.send(regia_agent::server::Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("send request");
            self.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
            self.app.update();
            answer.recv_timeout(HANG_GUARD).expect("response")
        }

        fn call_ok(&mut self, method: &str, params: Value) -> Value {
            let resp = self.call(method, params);
            assert!(resp.error.is_none(), "{method} failed: {:?}", resp.error);
            resp.result.expect("result")
        }

        fn start(&mut self, mode: Mode) -> u64 {
            let res = self.call_ok(
                "editor.agent_sessions",
                json!({"action": "start", "command": "TurnFixture", "mode": mode}),
            );
            let id = res["id"].as_u64().expect("session id");
            self.wait_for_text(id, "ready");
            id
        }

        fn wait_until(&mut self, mut predicate: impl FnMut(&mut World) -> bool, what: &str) {
            let deadline = Instant::now() + HANG_GUARD;
            while Instant::now() < deadline {
                tick(self.app.world_mut());
                if predicate(self.app.world_mut()) {
                    return;
                }
                let _ = self.events.recv_timeout(Duration::from_millis(20));
            }
            panic!("timed out waiting for {what}");
        }

        fn wait_for_text(&mut self, session_id: u64, needle: &str) {
            self.wait_until(
                |world| {
                    crate::agent_sessions::session_snapshot(world, session_id)
                        .and_then(|s| s["messages"].as_array().cloned())
                        .is_some_and(|msgs| {
                            msgs.iter()
                                .any(|m| m["text"].as_str().is_some_and(|t| t.contains(needle)))
                        })
                },
                needle,
            );
        }

        fn scene_ron(&mut self) -> String {
            let open = self.app.world().resource::<crate::level_io::OpenLevel>().id;
            crate::level_io::adopt_runtime_spawns(self.app.world_mut(), open);
            let mut level =
                crate::level_io::snapshot_saved_level(self.app.world_mut(), open).expect("snapshot level");
            crate::level_io::keep_layer_binding(self.app.world_mut(), open, &mut level.scene);
            level.to_ron_string().expect("encode level")
        }
    }

    impl Drop for TurnHarness {
        fn drop(&mut self) {
            self.app.world_mut().remove_resource::<AgentSessions>();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Out-of-process fixture child driven by stdin JSON lines for `agent_turns` tests.
    #[test]
    #[ignore]
    fn turn_fixture_agent() {
        if std::env::var_os("REGIA_AGENT_LINE_PROTOCOL").is_none() {
            return;
        }
        let (mut client, _) =
            regia_agent::client::Client::connect_tool_from_env().expect("connect hosted tool");
        // libtest prints the test name without a trailing newline; start JSON lines cleanly.
        println!();
        let mut out = std::io::stdout().lock();
        let emit = |out: &mut std::io::StdoutLock<'_>, value: Value| {
            writeln!(out, "{value}").expect("write stdout");
            out.flush().expect("flush stdout");
        };
        emit(&mut out, json!({"kind": "message", "text": "ready"}));
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["kind"] == "plan_decision" {
                emit(
                    &mut out,
                    json!({"kind": "message", "text": format!("plan_decided:{}", msg["approved"])}),
                );
                emit(&mut out, json!({"kind": "turn_end"}));
                continue;
            }
            if msg["kind"] != "message" {
                continue;
            }
            let text = msg["text"].as_str().unwrap_or_default();
            let retry_of = msg.get("retry_of").cloned().unwrap_or(Value::Null);
            let Ok(cmd) = serde_json::from_str::<Value>(text) else {
                emit(
                    &mut out,
                    json!({"kind": "message", "text": format!("echo:{text}|retry_of:{retry_of}")}),
                );
                emit(&mut out, json!({"kind": "turn_end"}));
                continue;
            };
            match cmd["op"].as_str() {
                Some("spawn3") => {
                    for i in 1..=3 {
                        let name = format!("TurnBox-{i}");
                        let _ = client.call(
                            "editor.spawn",
                            json!({"name": name, "translation": [i as f32, 0.0, 0.0]}),
                        );
                    }
                    emit(
                        &mut out,
                        json!({"kind": "message", "text": format!("spawned3|retry_of:{retry_of}")}),
                    );
                    if cmd["end"].as_bool().unwrap_or(true) {
                        emit(&mut out, json!({"kind": "turn_end"}));
                    }
                }
                Some("accept_retry") => {
                    emit(&mut out, json!({"kind": "accepts", "kinds": ["retry"]}));
                    emit(&mut out, json!({"kind": "message", "text": "accepted_retry"}));
                    emit(&mut out, json!({"kind": "turn_end"}));
                }
                Some("bad_accepts") => {
                    let too_many: Vec<String> = (0..33).map(|i| format!("k{i}")).collect();
                    emit(&mut out, json!({"kind": "accepts", "kinds": too_many}));
                }
                Some("plan") => {
                    emit(
                        &mut out,
                        json!({"kind": "plan", "steps": ["Add arena cover", "Bake lighting"]}),
                    );
                }
                _ => {
                    emit(
                        &mut out,
                        json!({"kind": "message", "text": format!("seen:{text}|retry_of:{retry_of}")}),
                    );
                    emit(&mut out, json!({"kind": "turn_end"}));
                }
            }
        }
    }

    #[test]
    fn undo_turn_restores_world_snapshot_and_refuses_later_user_edits_until_forced() {
        let mut h = TurnHarness::new();
        let before = h.scene_ron();
        let sid = h.start(Mode::Act);

        h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "send",
                "session": sid,
                "text": json!({"op": "spawn3", "end": true}).to_string()
            }),
        );
        h.wait_for_text(sid, "spawned3");
        h.wait_until(
            |w| {
                w.get_resource::<AgentTurnBook>()
                    .and_then(|b| b.turn(sid, 1))
                    .is_some_and(|t| t.state == TurnState::Closed && t.entries.len() == 3)
            },
            "turn 1 closed with 3 entries",
        );

        let history = h.call_ok("editor.history", json!({}));
        let entries = history["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 3, "three distinct undo entries, not merged");
        for entry in entries {
            assert_eq!(entry["author"]["kind"], "agent");
            assert_eq!(entry["author"]["client"], "TurnFixture");
            assert_eq!(entry["author"]["session"], sid);
            assert_eq!(entry["author"]["turn"], 1);
            assert!(entry["utc_unix_ms"].as_u64().unwrap_or(0) > 0);
        }

        // Manual UI edit after the turn (outside agent request → author.kind == "user").
        let manual_guid = regia_core::id::Guid::new_random();
        let mut manual_cmd = crate::command::SpawnEntities::new_entity(
            h.app.world_mut(),
            manual_guid,
            "ManualCrate",
            regia_scene::prelude::Transform::default(),
        )
        .expect("spawn manual");
        manual_cmd.apply(h.app.world_mut());
        crate::undo_agent::push_discrete(h.app.world_mut(), Box::new(manual_cmd));

        let history_after_manual = h.call_ok("editor.history", json!({}));
        let last = history_after_manual["entries"]
            .as_array()
            .expect("entries")
            .last()
            .expect("manual entry");
        assert_eq!(last["author"]["kind"], "user");

        // Refused without force: true.
        let refused = h.call(
            "editor.agent_sessions",
            json!({"action": "undo_turn", "session": sid, "turn": 1}),
        );
        let err = refused.error.expect("must refuse turn_not_undoable");
        assert_eq!(err.data.as_ref().expect("data")["code"], "turn_not_undoable");
        assert_eq!(err.data.as_ref().expect("data")["later_entries"], 1);

        // force: true undoes the manual edit and all 3 turn entries, restoring exact snapshot.
        let forced = h.call_ok(
            "editor.agent_sessions",
            json!({"action": "undo_turn", "session": sid, "turn": 1, "force": true}),
        );
        assert_eq!(forced["undone_turn"], 1);
        assert_eq!(forced["undone_entries"], 4);
        assert_eq!(h.scene_ron(), before, "exact world snapshot restored");
    }

    #[test]
    fn retry_turn_sends_retry_of_only_after_accepts_and_supports_text_override() {
        let mut h = TurnHarness::new();
        let before = h.scene_ron();
        let sid = h.start(Mode::Act);

        // Turn 1 before child announces `accepts`.
        h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "send",
                "session": sid,
                "text": json!({"op": "spawn3", "end": true}).to_string()
            }),
        );
        h.wait_for_text(sid, "spawned3|retry_of:null");

        // Retry without `accepts`: undoes turn 1 and resends WITHOUT retry_of.
        let retried1 = h.call_ok(
            "editor.agent_sessions",
            json!({"action": "retry_turn", "session": sid, "turn": 1}),
        );
        assert_eq!(retried1["retried_turn"], 1);
        assert_eq!(retried1["sent_retry_of"], false);
        assert_eq!(retried1["undone_entries"], 3);
        h.wait_until(
            |w| {
                w.get_resource::<AgentTurnBook>()
                    .and_then(|b| b.turn(sid, 2))
                    .is_some_and(|t| t.state == TurnState::Closed && t.entries.len() == 3)
            },
            "turn 2 closed",
        );

        // Now ask the child to announce `accepts: ["retry"]`.
        h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "send",
                "session": sid,
                "text": json!({"op": "accept_retry"}).to_string()
            }),
        );
        h.wait_for_text(sid, "accepted_retry");
        h.wait_until(
            |w| {
                w.get_resource::<AgentTurnBook>()
                    .is_some_and(|b| b.accepts(sid, "retry"))
            },
            "retry accepted",
        );

        // Retry turn 2 with text override: now child receives retry_of: 2!
        let retried2 = h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "retry_turn",
                "session": sid,
                "turn": 2,
                "text": "updated prompt"
            }),
        );
        assert_eq!(retried2["sent_retry_of"], true);
        h.wait_for_text(sid, "echo:updated prompt|retry_of:2");
        assert_eq!(h.scene_ron(), before, "turn 2 edits were undone by retry");
    }

    #[test]
    fn stop_mid_turn_keeps_entries_marks_interrupted_and_undo_turn_reverts_them() {
        let mut h = TurnHarness::new();
        let before = h.scene_ron();
        let sid = h.start(Mode::Act);

        // Child spawns 3 entities but does NOT print turn_end.
        h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "send",
                "session": sid,
                "text": json!({"op": "spawn3", "end": false}).to_string()
            }),
        );
        h.wait_for_text(sid, "spawned3");
        h.wait_until(
            |w| {
                w.get_resource::<AgentTurnBook>()
                    .and_then(|b| b.turn(sid, 1))
                    .is_some_and(|t| t.state == TurnState::Open && t.entries.len() == 3)
            },
            "3 entries in open turn",
        );

        let stopped = h.call_ok("editor.agent_sessions", json!({"action": "stop", "session": sid}));
        assert_eq!(stopped["running"], false);
        let turn1 = stopped["turns"][0].clone();
        assert_eq!(turn1["state"], "interrupted");
        assert_eq!(turn1["interrupted"], true);
        assert_eq!(turn1["applied_entry_count"], 3);
        assert_ne!(h.scene_ron(), before, "stop mid-turn keeps entries intact");

        // Owner explicitly undoes the interrupted turn.
        let undone = h.call_ok(
            "editor.agent_sessions",
            json!({"action": "undo_turn", "session": sid}),
        );
        assert_eq!(undone["undone_turn"], 1);
        assert_eq!(undone["undone_entries"], 3);
        assert_eq!(h.scene_ron(), before, "interrupted turn cleanly undone");
    }

    #[test]
    fn invalid_accepts_line_stops_the_session() {
        let mut h = TurnHarness::new();
        let sid = h.start(Mode::Ask);
        h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "send",
                "session": sid,
                "text": json!({"op": "bad_accepts"}).to_string()
            }),
        );
        h.wait_until(
            |w| !crate::agent_sessions::session_running(w, sid),
            "session stopped after invalid accepts",
        );
    }

    #[test]
    fn external_agent_turn_tags_edits_and_enforces_open_and_close_errors() {
        let mut h = TurnHarness::new();
        let started = h.call_ok(
            "editor.agent_turn",
            json!({"action": "begin", "label": "Exterior pass"}),
        );
        let turn_id = started["turn"].as_u64().expect("turn id");
        assert_eq!(started["state"], "open");

        // Nested begin fails with turn_open.
        let nested = h.call("editor.agent_turn", json!({"action": "begin"}));
        assert_eq!(
            nested.error.expect("turn_open").data.expect("data")["code"],
            "turn_open"
        );

        h.call_ok("editor.spawn", json!({"name": "ExtRock"}));
        let history = h.call_ok("editor.history", json!({}));
        let entry = &history["entries"][0];
        assert_eq!(entry["author"]["kind"], "agent");
        assert_eq!(entry["author"]["turn"], turn_id);
        assert!(entry["author"].get("session").is_none());

        let ended = h.call_ok("editor.agent_turn", json!({"action": "end"}));
        assert_eq!(ended["turn"], turn_id);
        assert_eq!(ended["state"], "closed");
        assert_eq!(ended["entries"].as_array().expect("entries").len(), 1);

        // Ending again with no open turn fails with turn_not_found.
        let missing = h.call("editor.agent_turn", json!({"action": "end"}));
        assert_eq!(
            missing.error.expect("turn_not_found").data.expect("data")["code"],
            "turn_not_found"
        );
    }

    #[test]
    fn plan_approval_creates_auto_marker_when_pref_enabled() {
        let mut h = TurnHarness::new();
        let sid = h.start(Mode::Act);
        h.call_ok(
            "editor.agent_sessions",
            json!({
                "action": "send",
                "session": sid,
                "text": json!({"op": "plan"}).to_string()
            }),
        );
        h.wait_until(
            |w| {
                crate::agent_sessions::session_snapshot(w, sid)
                    .is_some_and(|s| s["plan"].is_object() && s["plan"]["approved"] == false)
            },
            "plan arrived",
        );
        h.call_ok(
            "editor.agent_sessions",
            json!({"action": "send", "session": sid, "approve_plan": true}),
        );
        let listed = h.call_ok("editor.history_markers", json!({"action": "list"}));
        let markers = listed["markers"].as_array().expect("markers");
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0]["name"], "Add arena cover");
    }

    #[test]
    fn collaborator_and_tool_authors_appear_in_history() {
        let mut h = TurnHarness::new();
        // Collaborator entry via AuthoredEntry.
        let guid = regia_core::id::Guid::new_random();
        let mut spawn = crate::command::SpawnEntities::new_entity(
            h.app.world_mut(),
            guid,
            "CollabCrate",
            regia_scene::prelude::Transform::default(),
        )
        .expect("spawn");
        spawn.apply(h.app.world_mut());
        let collab_cmd = crate::collab::coedit::ecs::AuthoredEntry {
            author: crate::collab::coedit::Author {
                id: 3,
                label: "Ana".into(),
                remote: true,
            },
            inner: Box::new(spawn),
        };
        crate::undo_agent::push_discrete(h.app.world_mut(), Box::new(collab_cmd));

        // Scoped out-of-process tool edit. `process_scoped_requests` drains
        // `ScopedInbox` and sets `AgentCaller` for the call.
        let tokens = ToolTokens::default();
        let (_, scope) = tokens.issue(regia_agent::scope::ToolScope::new(
            "mesh-painter",
            [Permission::Read, Permission::EditScene],
            vec!["*".into()],
        ));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (reply, answer) = crossbeam_channel::bounded(1);
        tx.send(regia_agent::scope::ScopedInbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(9)),
                method: "editor.spawn".into(),
                params: json!({"name": "ToolProp"}),
            },
            reply,
            scope,
        })
        .expect("send scoped");
        h.app
            .world_mut()
            .insert_resource(regia_agent::scope::ScopedInbox { inbox: rx, tokens });
        h.app.update();
        assert!(answer.recv().expect("resp").error.is_none());

        let history = h.call_ok("editor.history", json!({}));
        let entries = history["entries"].as_array().expect("entries");
        assert_eq!(entries[0]["author"]["kind"], "collaborator");
        assert_eq!(entries[0]["author"]["participant"], "Ana");
        assert_eq!(entries[1]["author"]["kind"], "tool");
        assert_eq!(entries[1]["author"]["client"], "mesh-painter");
    }

    #[test]
    fn agent_sessions_snapshot_and_history_jsonl_include_turn() {
        let mut h = TurnHarness::new();
        let sid = h.start(Mode::Act);
        h.call_ok(
            "editor.agent_sessions",
            json!({"action": "send", "session": sid, "text": "hello turn"}),
        );
        h.wait_for_text(sid, "echo:hello turn");
        let snap = agent_sessions(h.app.world_mut(), &json!({"action": "list"})).expect("list");
        let session = &snap["sessions"][0];
        let user_msg = session["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|m| m["role"] == "user")
            .expect("user message");
        assert_eq!(user_msg["turn"], 1);
    }
}
