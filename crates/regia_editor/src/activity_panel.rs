// SPDX-License-Identifier: MPL-2.0
//! Session audit calls and undo edits in one monotonic timeline (ADR-7841).

use crate::command::{EditorCommand, UndoStack};
use crate::viewport_agent::Handler;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_agent::{AuditEntry, AuditLog, AuditObserver};
use regia_ecs::prelude::*;
use regia_ecs::reflect::AppTypeRegistry;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

const CAP: usize = 2000;
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// One session activity item. Sequence ids are cursors, not wall-clock timestamps.
#[derive(Debug, Clone, Serialize)]
pub struct ActivityEntry {
    /// Monotonic process sequence, suitable for `editor.activity {since}`.
    pub seq: u64,
    /// Unix milliseconds for display; never used to order session entries.
    pub unix_ms: u64,
    /// `agent` or `user`.
    pub source: String,
    /// Agent connection name (`Agent` before hello), or `User`.
    pub who: String,
    /// RPC method or editor command description prefixed with edit/undo/redo.
    pub method: String,
    /// Touched entity ids, when known.
    pub entities: Vec<u64>,
    /// Touched asset paths, when known.
    pub assets: Vec<String>,
    /// `ok`, `error`, `expired`, `deferred`, or `board`.
    pub outcome: String,
    /// True when this row's edit still has a before/after snapshot in this process.
    ///
    /// The snapshot itself is not part of the activity JSON. `editor.activity_diff` reads it.
    /// Rows loaded from an older audit file stay false.
    pub has_diff: bool,
}

impl ActivityEntry {
    fn new(source: &str, who: &str, method: String, unix_ms: u64) -> Self {
        Self {
            seq: SEQUENCE.fetch_add(1, Ordering::Relaxed),
            unix_ms,
            source: source.to_owned(),
            who: who.to_owned(),
            method,
            entities: Vec::new(),
            assets: Vec::new(),
            outcome: "ok".to_owned(),
            has_diff: false,
        }
    }
}

/// UndoStack's bounded journal, separate from the coalescing undo entries.
#[derive(Default)]
pub(crate) struct CommandActivity {
    entries: VecDeque<ActivityEntry>,
    agent_call: bool,
    pending_entities: Vec<u64>,
    pending_assets: Vec<String>,
    /// Sequence of the edit row that still needs its undo id.
    awaiting: Option<u64>,
    /// Undo entry id for a row whose snapshot is pending or ready.
    undo_ids: HashMap<u64, u64>,
    /// Before/after snapshots keyed by activity sequence.
    diffs: HashMap<u64, crate::activity_diff::Snap>,
}

impl CommandActivity {
    #[tracing::instrument(skip_all)]
    pub(crate) fn record(&mut self, command: &dyn EditorCommand, operation: &str) {
        let mut entry = ActivityEntry::new(
            "user",
            "User",
            format!("{operation}: {}", command.description()),
            regia_agent::unix_ms_now(),
        );
        targets(command, &mut entry.entities, &mut entry.assets);
        entry.entities.sort_unstable();
        entry.entities.dedup();
        entry.assets.sort();
        entry.assets.dedup();
        if self.agent_call {
            // The agent row is the call, not a second user edit of the same command.
            self.pending_entities.extend(entry.entities);
            self.pending_assets.extend(entry.assets);
        } else {
            let seq = entry.seq;
            self.push_row(entry);
            // Only the edit row keeps a diff. Undo and redo rows name the same command
            // without a second snapshot.
            if operation == "edit" {
                self.awaiting = Some(seq);
            }
        }
    }

    /// Attaches `id` to the edit row `record` just pushed. A later stamp does not move
    /// an id onto an older row.
    pub(crate) fn stamp_undo(&mut self, id: u64) {
        let Some(seq) = self.awaiting.take() else {
            return;
        };
        if self.entries.back().is_some_and(|entry| entry.seq == seq) {
            self.undo_ids.insert(seq, id);
        }
    }

    /// Moves the rows of undo entry `from` to entry `to` (`from` became part of it).
    pub(crate) fn restamp_undo(&mut self, from: u64, to: u64) {
        for id in self.undo_ids.values_mut().filter(|id| **id == from) {
            *id = to;
        }
    }

    /// Drops the rows of undo entry `id`: its command turned out to change nothing.
    pub(crate) fn forget_undo(&mut self, id: u64) {
        let (entries, diffs) = (&mut self.entries, &mut self.diffs);
        self.undo_ids.retain(|seq, undo| {
            let keep = *undo != id;
            if !keep {
                entries.retain(|entry| entry.seq != *seq);
                diffs.remove(seq);
            }
            keep
        });
    }

    /// The newest row, for [`forget_after`](Self::forget_after).
    pub(crate) fn mark(&self) -> Option<u64> {
        self.entries.back().map(|entry| entry.seq)
    }

    /// Drops the rows recorded after `mark`: what they describe did not happen.
    pub(crate) fn forget_after(&mut self, mark: Option<u64>) {
        while let Some(entry) = self
            .entries
            .pop_back_if(|entry| mark.is_none_or(|mark| entry.seq > mark))
        {
            self.diffs.remove(&entry.seq);
            self.undo_ids.remove(&entry.seq);
        }
    }

    /// Sequences whose command is known and whose snapshot is not stored yet.
    pub(crate) fn pending_ids(&self) -> Vec<(u64, u64)> {
        self.undo_ids
            .iter()
            .filter(|(seq, _)| !self.diffs.contains_key(seq))
            .map(|(seq, id)| (*seq, *id))
            .collect()
    }

    /// Stores `snap` for `seq`, or clears the pending id when the command recorded nothing.
    pub(crate) fn finish(&mut self, seq: u64, snap: crate::activity_diff::Snap) {
        let kept = if let Some(entry) = self.entries.iter_mut().find(|entry| entry.seq == seq) {
            let kept = !snap.is_empty();
            entry.has_diff = kept;
            kept
        } else {
            false
        };
        if kept {
            self.diffs.insert(seq, snap);
        } else {
            self.undo_ids.remove(&seq);
            self.diffs.remove(&seq);
        }
    }

    fn push_row(&mut self, entry: ActivityEntry) {
        if self.entries.len() == CAP
            && let Some(old) = self.entries.pop_front()
        {
            self.diffs.remove(&old.seq);
            self.undo_ids.remove(&old.seq);
        }
        self.entries.push_back(entry);
    }
}

fn targets(command: &dyn EditorCommand, entities: &mut Vec<u64>, assets: &mut Vec<String>) {
    use crate::command::*;
    let (extra_entities, extra_assets) = command.activity_targets();
    entities.extend(extra_entities);
    assets.extend(extra_assets);
    macro_rules! target {
        ($ty:ty) => {
            if let Some(command) = downcast_to::<$ty>(command) {
                entities.push(command.entity);
            }
        };
    }
    target!(SetProperty);
    target!(SetTransform);
    target!(Reparent);
    target!(AddComponent);
    target!(RemoveComponent);
    target!(SetPrefabOverrides);
    if let Some(command) = downcast_to::<CommandGroup>(command) {
        for child in &command.commands {
            targets(child.as_ref(), entities, assets);
        }
    }
    if let Some(command) = downcast_to::<crate::hierarchy_ops::CommandBatch>(command) {
        for child in &command.commands {
            targets(child.as_ref(), entities, assets);
        }
    }
    if let Some(command) = downcast_to::<crate::hierarchy_ops::ReparentEntities>(command) {
        entities.extend(command.moves.iter().map(|movement| movement.entity.bits));
    }
    if let Some(command) = downcast_to::<crate::viewport_ops::GizmoEdit>(command) {
        entities.extend(command.entries.iter().map(|entry| entry.0));
        if let Some(duplicate) = &command.duplicate {
            targets(duplicate.as_ref(), entities, assets);
        }
    }
    if let Some(command) = downcast_to::<TransformGesture>(command) {
        entities.push(command.0.entity);
    }
    if let Some(command) = downcast_to::<SpawnedRoots>(command) {
        entities.extend(&command.entities);
    }
    if let Some(command) = downcast_to::<DespawnEntities>(command) {
        entities.extend(&command.entities);
    }
    if let Some(command) = downcast_to::<SetProperty>(command)
        && let Some(path) = command
            .new
            .try_downcast_ref::<String>()
            .filter(|path| path.starts_with("assets/"))
    {
        assets.push(path.clone());
    }
}

#[derive(Resource, Default)]
struct ActivityPanel {
    history_loaded: bool,
    entries: VecDeque<ActivityEntry>,
    source: String,
    method: String,
    last_action: Option<u64>,
    /// Activity sequence whose diff is open in the detail pane. `None` skips the diff.
    open_diff: Option<u64>,
    undo_ids: HashMap<u64, u64>,
    diffs: HashMap<u64, crate::activity_diff::Snap>,
    /// Frame of the last Session archives request (egui runs the UI twice per frame).
    archive_action: Option<u64>,
    /// Refusal message of the last Session archives request.
    archive_error: Option<String>,
}

fn begin(world: &mut World) {
    let mut stack = world.get_resource_or_insert_with(UndoStack::new);
    stack.activity.agent_call = true;
    stack.activity.pending_entities.clear();
    stack.activity.pending_assets.clear();
}

fn recorded(world: &mut World, audit: &AuditEntry<'_>, params: &Value) {
    let who = if audit.client.is_empty() {
        "Agent"
    } else {
        audit.client
    };
    let mut entry = ActivityEntry::new("agent", who, audit.method.to_owned(), audit.unix_ms);
    entry.outcome = audit.outcome.to_owned();
    // The command sits inside the stack resource. Take the stack out so the snapshot
    // can read the world (names, the type registry) without borrowing it twice.
    let mut stack = world.remove_resource::<UndoStack>();
    if let Some(held) = stack.as_mut() {
        held.activity.agent_call = false;
        entry.entities = std::mem::take(&mut held.activity.pending_entities);
        entry.assets = std::mem::take(&mut held.activity.pending_assets);
    }
    // Refused requests are observed too; the bounded extraction never keeps a client-supplied list whole.
    let (entities, assets) = regia_agent::audit_targets(params);
    entry.entities.extend(entities);
    entry.assets.extend(assets);
    // Successful spawn-style methods report new entity ids in the existing change log.
    if audit.outcome == "ok"
        && let Some(change) = world
            .get_resource::<regia_agent::ChangeLog>()
            .and_then(|log| log.records.last())
            .filter(|change| change.method == audit.method && change.frame == audit.frame)
        && let Some(entity) = change.summary.get("entity").and_then(Value::as_u64)
    {
        entry.entities.push(entity);
    }
    entry.entities.sort_unstable();
    entry.entities.dedup();
    entry.assets.sort();
    entry.assets.dedup();
    // Key off this call's undo link. The stack's audit id stays set for later reads,
    // and a read must not inherit the previous edit.
    let undo_id = audit.undo_entry;
    let snap = undo_id.and_then(|id| {
        let held = stack.as_ref()?;
        let registry = world.get_resource::<AppTypeRegistry>()?.clone();
        let registry = registry.read();
        held.command(id)
            .map(|command| crate::activity_diff::capture(world, &registry, command))
    });
    if let Some(held) = stack {
        world.insert_resource(held);
    }
    crate::agent_presence::note_agent_touch(world, &entry.entities, audit.method, audit.outcome);
    let mut panel = world.get_resource_or_insert_with(ActivityPanel::default);
    let seq = entry.seq;
    push_panel(&mut panel, entry);
    if let Some(snap) = snap.filter(|snap| !snap.is_empty()) {
        if let Some(row) = panel.entries.iter_mut().find(|row| row.seq == seq) {
            row.has_diff = true;
        }
        if let Some(id) = undo_id {
            panel.undo_ids.insert(seq, id);
        }
        panel.diffs.insert(seq, snap);
    }
}

/// Installs the optional audit observer and reads the existing, bounded JSONL log once.
/// Audit rows written before KI-ED-119 did not store targets, so their target lists are empty.
pub fn install(world: &mut World) {
    world.insert_resource(AuditObserver {
        ready: load_history,
        begin,
        recorded,
    });
    world.get_resource_or_insert_with(ActivityPanel::default);
    load_history(world);
}

fn load_history(world: &mut World) {
    if world
        .get_resource::<ActivityPanel>()
        .is_some_and(|panel| panel.history_loaded)
    {
        return;
    }
    let Some(path) = world.get_resource::<AuditLog>().and_then(|log| log.path.clone()) else {
        return;
    };
    let mut panel = world.remove_resource::<ActivityPanel>().unwrap_or_default();
    panel.history_loaded = true;
    {
        use std::io::{BufRead, Read, Seek, SeekFrom};
        if let Ok(mut file) = std::fs::File::open(path) {
            let length = file.metadata().map_or(0, |meta| meta.len());
            let start = length.saturating_sub(1024 * 1024);
            if file.seek(SeekFrom::Start(start)).is_ok() {
                for (index, line) in std::io::BufReader::new(file.take(1024 * 1024))
                    .lines()
                    .enumerate()
                {
                    if index == 0 && start > 0 {
                        continue;
                    }
                    let line = match line {
                        Ok(line) => line,
                        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
                        Err(_) => break,
                    };
                    let Ok(row) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Some(method) = row["method"].as_str() else {
                        continue;
                    };
                    let mut entry = ActivityEntry::new(
                        "agent",
                        row["client"]
                            .as_str()
                            .filter(|client| !client.is_empty())
                            .unwrap_or("Agent"),
                        method.to_owned(),
                        row["unix_ms"].as_u64().unwrap_or(0),
                    );
                    entry.outcome = row["outcome"].as_str().unwrap_or("unknown").to_owned();
                    // Rows written since KI-ED-119 carry their targets; older rows have none.
                    if let Some(list) = row["entities"].as_array() {
                        entry.entities = list
                            .iter()
                            .filter_map(Value::as_u64)
                            .take(regia_agent::MAX_AUDIT_ENTITIES)
                            .collect();
                    }
                    if let Some(list) = row["assets"].as_array() {
                        entry.assets = list
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|path| {
                                path.starts_with("assets/") && path.len() <= regia_agent::MAX_AUDIT_PATH_BYTES
                            })
                            .take(4)
                            .map(str::to_owned)
                            .collect();
                    }
                    push_panel(&mut panel, entry);
                }
            }
        }
    }
    world.insert_resource(panel);
}

/// Keeps session activity when a level/prefab switch replaces its undo stack.
pub(crate) fn retain_commands(world: &mut World) {
    // Snapshot while the commands are still on the stack. The replacement stack is empty,
    // so a later lookup of the live command would drop `has_diff`.
    ensure_diffs(world);
    let taken = world.get_resource_mut::<UndoStack>().map(|mut stack| {
        (
            std::mem::take(&mut stack.activity.entries),
            std::mem::take(&mut stack.activity.diffs),
            std::mem::take(&mut stack.activity.undo_ids),
        )
    });
    let Some((entries, diffs, undo_ids)) = taken else {
        return;
    };
    if entries.is_empty() && diffs.is_empty() {
        return;
    }
    let mut panel = world.get_resource_or_insert_with(ActivityPanel::default);
    panel.diffs.extend(diffs);
    panel.undo_ids.extend(undo_ids);
    panel.entries.extend(entries);
    panel.entries.make_contiguous().sort_by_key(|entry| entry.seq);
    while panel.entries.len() > CAP {
        if let Some(old) = panel.entries.pop_front() {
            panel.diffs.remove(&old.seq);
            panel.undo_ids.remove(&old.seq);
            if panel.open_diff == Some(old.seq) {
                panel.open_diff = None;
            }
        }
    }
}

/// Fills user-edit snapshots whose undo id is known and whose JSON is not stored yet.
pub(crate) fn ensure_diffs(world: &mut World) {
    let Some(mut stack) = world.remove_resource::<UndoStack>() else {
        return;
    };
    let pending = stack.activity.pending_ids();
    if pending.is_empty() {
        world.insert_resource(stack);
        return;
    }
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        world.insert_resource(stack);
        return;
    };
    let registry = registry.read();
    let mut finished = Vec::with_capacity(pending.len());
    for (seq, id) in pending {
        let snap = stack
            .command(id)
            .map(|command| crate::activity_diff::capture(world, &registry, command))
            .unwrap_or_default();
        finished.push((seq, snap));
    }
    drop(registry);
    for (seq, snap) in finished {
        stack.activity.finish(seq, snap);
    }
    world.insert_resource(stack);
}

/// One activity row and its snapshot, copied so the caller can keep using the world.
pub(crate) struct ActivityHit {
    /// RPC method or edit/undo/redo description.
    pub method: String,
    /// Connection name or `User`.
    pub who: String,
    /// Whether a non-empty snapshot is stored for this row.
    pub has_diff: bool,
    /// The stored snapshot, when this row has one.
    pub snap: Option<crate::activity_diff::Snap>,
    /// Undo entry id this row was stamped with.
    pub undo_id: Option<u64>,
}

/// The activity row `seq` from the panel or the live undo journal.
pub(crate) fn find_activity(world: &World, seq: u64) -> Option<ActivityHit> {
    if let Some(hit) = world
        .get_resource::<ActivityPanel>()
        .and_then(|panel| hit_from(panel, seq))
    {
        return Some(hit);
    }
    world
        .get_resource::<UndoStack>()
        .and_then(|stack| hit_from_command(&stack.activity, seq))
}

fn hit_from(panel: &ActivityPanel, seq: u64) -> Option<ActivityHit> {
    let entry = panel.entries.iter().find(|entry| entry.seq == seq)?;
    Some(ActivityHit {
        method: entry.method.clone(),
        who: entry.who.clone(),
        has_diff: entry.has_diff,
        snap: panel.diffs.get(&seq).cloned(),
        undo_id: panel.undo_ids.get(&seq).copied(),
    })
}

fn hit_from_command(activity: &CommandActivity, seq: u64) -> Option<ActivityHit> {
    let entry = activity.entries.iter().find(|entry| entry.seq == seq)?;
    Some(ActivityHit {
        method: entry.method.clone(),
        who: entry.who.clone(),
        has_diff: entry.has_diff,
        snap: activity.diffs.get(&seq).cloned(),
        undo_id: activity.undo_ids.get(&seq).copied(),
    })
}

fn push_panel(panel: &mut ActivityPanel, entry: ActivityEntry) {
    if panel.entries.len() == CAP
        && let Some(old) = panel.entries.pop_front()
    {
        panel.diffs.remove(&old.seq);
        panel.undo_ids.remove(&old.seq);
        if panel.open_diff == Some(old.seq) {
            panel.open_diff = None;
        }
    }
    panel.entries.push_back(entry);
}

fn activity(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let invalid = |message| {
        RpcError::new(
            INVALID_PARAMS,
            "activity_filter",
            message,
            "Use since: unsigned sequence; source: all/user/agent; method: substring",
        )
    };
    let since = match params.get("since") {
        None => 0,
        Some(value) => value.as_u64().ok_or_else(|| invalid("since must be unsigned"))?,
    };
    let source = match params.get("source") {
        None => "all",
        Some(value) => value
            .as_str()
            .filter(|source| ["all", "user", "agent"].contains(source))
            .ok_or_else(|| invalid("Unknown source"))?,
    };
    let method = match params.get("method") {
        None => "",
        Some(value) => value.as_str().ok_or_else(|| invalid("method must be text"))?,
    };
    ensure_diffs(world);
    let mut entries: Vec<_> = world
        .get_resource::<ActivityPanel>()
        .into_iter()
        .flat_map(|panel| panel.entries.iter())
        .chain(
            world
                .get_resource::<UndoStack>()
                .into_iter()
                .flat_map(|stack| stack.activity.entries.iter()),
        )
        .filter(|entry| {
            entry.seq > since && (source == "all" || source == entry.source) && entry.method.contains(method)
        })
        .cloned()
        .collect();
    entries.sort_by_key(|entry| entry.seq);
    let next = entries.last().map_or(since, |entry| entry.seq);
    Ok(json!({"entries": entries, "next": next}))
}

/// Activity protocol method and its typed parameter contract.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.activity",
            tool: "editor_activity",
            description: "Browse agent calls and this session's undo edits in sequence order.",
            params: &[
                ParamSchema {
                    name: "since",
                    kind: "number",
                    required: false,
                    description: "Exclusive sequence cursor; default 0.",
                },
                ParamSchema {
                    name: "source",
                    kind: "string",
                    required: false,
                    description: "all (default), user or agent.",
                },
                ParamSchema {
                    name: "method",
                    kind: "string",
                    required: false,
                    description: "Method/command substring filter.",
                },
            ],
            result: "{entries: [{seq, unix_ms, source, who, method, entities, assets, outcome, has_diff}], next}",
            mutating: false,
            permission: Permission::Read,
        },
        activity as Handler,
    )]
}

/// An activity row's time (ADR-8586): `HH:MM:SS` local wall time of `unix_ms` at
/// `offset_secs` east of UTC, and the full timestamp for the row's tooltip
/// (`2026-11-18 12:01:02.345 UTC-05:00`). The agent's `editor.activity` keeps `unix_ms`.
#[must_use]
pub fn wall_time(unix_ms: u64, offset_secs: i32) -> (String, String) {
    let ms = i64::try_from(unix_ms).unwrap_or(i64::MAX);
    let local = ms.div_euclid(1000) + i64::from(offset_secs);
    // `YYYY-MM-DDTHH:MM:SSZ` of the shifted instant: its fields are the local date and time.
    let stamp = crate::content::rfc3339_from_unix(local);
    let date = stamp.get(..10).unwrap_or("");
    let clock = stamp.get(11..19).unwrap_or("").to_owned();
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let off = offset_secs.unsigned_abs();
    let full = format!(
        "{date} {clock}.{:03} UTC{sign}{:02}:{:02}",
        ms.rem_euclid(1000),
        off / 3600,
        off % 3600 / 60
    );
    (clock, full)
}

/// Keyboard-accessible Activity tab with source/method filters and entity selection.
#[tracing::instrument(skip_all)]
pub fn panel(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world.remove_resource::<ActivityPanel>().unwrap_or_default();
    if panel.source.is_empty() {
        panel.source = "all".to_owned();
    }
    ui.horizontal(|ui| {
        ui.label(tr!("ed-activity-panel-source", "Source"));
        let sources = [
            ("all", tr!("ed-activity-panel-source-all", "all")),
            ("agent", tr!("ed-activity-panel-source-agent", "agent")),
            ("user", tr!("ed-activity-panel-source-user", "user")),
        ];
        for (source, text) in sources {
            ui.selectable_value(&mut panel.source, source.to_owned(), text);
        }
    });
    let label = ui.label(tr!("ed-activity-panel-method-filter", "Method filter"));
    ui.add(
        crate::controls::floor_singleline(ui, &mut panel.method)
            .hint_text(tr!("ed-activity-panel-method-or-command", "Method or command")),
    )
    .labelled_by(label.id);
    let params = json!({"source": panel.source, "method": panel.method});
    world.insert_resource(panel);
    archives(ui, world);
    let entries = activity(world, &params).unwrap_or_else(|_| json!({"entries": []}));
    let frame = ui.ctx().cumulative_frame_nr();
    // Rows show local wall time, each with the offset in force at its own instant (ADR-8586,
    // KI-ED-070). On Windows that is the Dynamic DST rule for the instant's local year. The
    // offsets of a quarter hour are remembered for a few hundred frames.
    let offsets_id = egui::Id::new("activity-row-offsets");
    let mut offsets: std::collections::HashMap<i64, i32> = if frame.is_multiple_of(OFFSET_CACHE_FRAMES) {
        std::collections::HashMap::new()
    } else {
        ui.ctx().data_mut(|d| d.get_temp(offsets_id)).unwrap_or_default()
    };
    egui::ScrollArea::vertical().show(ui, |ui| {
        for entry in entries["entries"].as_array().into_iter().flatten() {
            ui.push_id(entry["seq"].as_u64().unwrap_or(0), |ui| {
                let unix_ms = entry["unix_ms"].as_u64().unwrap_or(0);
                let offset = row_offset(&mut offsets, unix_ms);
                let (clock, full) = wall_time(unix_ms, offset);
                ui.label(format!(
                    "{clock} · {} · {} · {}",
                    entry["who"].as_str().unwrap_or(""),
                    entry["method"].as_str().unwrap_or(""),
                    entry["outcome"].as_str().unwrap_or("")
                ))
                .on_hover_text(full);
                for bits in entry["entities"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_u64)
                {
                    crate::agent_presence::activity_dot(ui, world, bits);
                    let entity = crate::command::resolve_entity(world, bits);
                    if crate::agent_parity::action_enabled(
                        ui,
                        entity.is_some(),
                        &crate::agent_parity::ACTIVITY_SELECT,
                        Some(format!("Select entity {bits}")),
                    )
                    .clicked()
                        && world.resource::<ActivityPanel>().last_action != Some(frame)
                        && let Some(entity) = entity
                    {
                        world
                            .get_resource_or_insert_with(crate::selection::Selection::default)
                            .select(entity, crate::selection::SelectMode::Replace);
                        world.resource_mut::<ActivityPanel>().last_action = Some(frame);
                    }
                }
                if entry["has_diff"].as_bool() == Some(true) {
                    let seq = entry["seq"].as_u64().unwrap_or(0);
                    // After the row's entity buttons, so Tab still reaches "Select entity" first.
                    let label = format!("{} {seq}", tr!("ed-activity-panel-diff", "Diff"));
                    if ui.button(label).clicked()
                        && world.resource::<ActivityPanel>().last_action != Some(frame)
                    {
                        world.resource_mut::<ActivityPanel>().open_diff = Some(seq);
                        world.resource_mut::<ActivityPanel>().last_action = Some(frame);
                    }
                }
                for asset in entry["assets"].as_array().into_iter().flatten() {
                    ui.label(asset.as_str().unwrap_or(""));
                }
            });
        }
    });
    // The detail is outside the scroll and only when a row is open, so a closed panel does no diff work.
    let open = world
        .get_resource::<ActivityPanel>()
        .and_then(|panel| panel.open_diff);
    if let Some(seq) = open {
        draw_diff(ui, world, seq, frame);
    }
    ui.ctx().data_mut(|d| d.insert_temp(offsets_id, offsets));
}

/// The open row's before/after, using the same `editor.activity_diff` result as the agent.
fn draw_diff(ui: &mut egui::Ui, world: &mut World, seq: u64, frame: u64) {
    let sentence = match crate::activity_diff::later_undo(world, seq) {
        crate::activity_diff::LaterUndo::Only => {
            tr!(
                "ed-activity-panel-diff-only",
                "editor.undo_to undoes this entry only"
            )
        }
        crate::activity_diff::LaterUndo::Later(count) => tr!(
            "ed-activity-panel-diff-later",
            "editor.undo_to also undoes { $count } later entries",
            count = count
        ),
        crate::activity_diff::LaterUndo::Unapplied => tr!(
            "ed-activity-panel-diff-unapplied",
            "This entry is on the redo branch. editor.undo_to only restores applied history, linearly."
        ),
    };
    match crate::activity_diff::activity_diff(world, &json!({"seq": seq})) {
        Ok(value) => {
            ui.label(sentence);
            for entity in value["entities"].as_array().into_iter().flatten() {
                ui.label(entity["change"].as_str().unwrap_or(""));
                let bits = entity["id"].as_u64().unwrap_or(0);
                let resolved = crate::command::resolve_entity(world, bits);
                if crate::agent_parity::action_enabled(
                    ui,
                    resolved.is_some(),
                    &crate::agent_parity::ACTIVITY_SELECT,
                    Some(format!("Select entity {bits}")),
                )
                .clicked()
                    && world.resource::<ActivityPanel>().last_action != Some(frame)
                    && let Some(entity) = resolved
                {
                    world
                        .get_resource_or_insert_with(crate::selection::Selection::default)
                        .select(entity, crate::selection::SelectMode::Replace);
                    world.resource_mut::<ActivityPanel>().last_action = Some(frame);
                }
            }
        }
        Err(error) => {
            let code = error
                .data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("activity_no_diff");
            ui.label(code);
        }
    }
}

/// Rows the Session archives section draws at most; agents page the rest.
const ARCHIVE_PANEL_ROWS: usize = 64;

/// The Session archives section (spec 127 § 11.1): the listing (read when the section first draws
/// and on Refresh archives, never per frame), Open archive per entry, and the open archive's
/// summary, first rows and Close archive. Every control calls `editor.collab_archive`.
#[tracing::instrument(skip_all)]
fn archives(ui: &mut egui::Ui, world: &mut World) {
    use crate::agent_parity::{ACTIVITY_ARCHIVE_CLOSE, ACTIVITY_ARCHIVE_OPEN, ACTIVITY_ARCHIVE_REFRESH};
    use crate::collab::coedit::archive::{self, ArchiveView};
    ui.separator();
    ui.label(tr!("ed-activity-panel-archives", "Session archives"));
    let has_project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .is_some_and(|project| project.root.is_some());
    if !has_project {
        ui.label(tr!(
            "ed-activity-panel-archive-no-project",
            "Open a project to see session archives."
        ));
        return;
    }
    let mut request = None;
    // A failed first listing waits for Refresh archives instead of reading the directory again
    // every frame.
    let failed = world
        .get_resource::<ActivityPanel>()
        .is_some_and(|panel| panel.archive_error.is_some());
    if !failed
        && !world
            .get_resource::<ArchiveView>()
            .is_some_and(|view| view.listed)
    {
        request = Some(json!({"action": "list"}));
    }
    if crate::agent_parity::action_button(ui, &ACTIVITY_ARCHIVE_REFRESH).clicked() {
        request = Some(json!({"action": "list"}));
    }
    let view = world.get_resource::<ArchiveView>();
    let listing = view.map(|view| view.listing.as_slice()).unwrap_or_default();
    if listing.is_empty() && view.is_some_and(|view| view.listed) {
        ui.label(tr!("ed-activity-panel-archive-none", "No session archives."));
    }
    if view.is_some_and(|view| view.truncated) {
        ui.label(tr!(
            "ed-activity-panel-archive-truncated",
            "Only the newest 256 archives are listed."
        ));
    }
    egui::ScrollArea::vertical()
        .id_salt("activity-archive-list")
        .max_height(120.0)
        .show(ui, |ui| {
            for entry in listing {
                let text = tr!(
                    "ed-activity-panel-archive-open-epoch",
                    "Open archive { $epoch }",
                    epoch = entry.epoch
                );
                if crate::agent_parity::action_enabled(ui, true, &ACTIVITY_ARCHIVE_OPEN, Some(text)).clicked()
                {
                    request = Some(json!({"action": "open", "epoch": entry.epoch}));
                }
            }
        });
    if let Some(open) = view.and_then(|view| view.open.as_ref()) {
        let header = &open.header;
        ui.label(tr!(
            "ed-activity-panel-archive-summary",
            "{ $level } · epoch { $epoch } · sequence { $seq } · { $rows } rows",
            level = header.level,
            epoch = header.epoch,
            seq = header.seq,
            rows = open.rows.len()
        ));
        if crate::agent_parity::action_button(ui, &ACTIVITY_ARCHIVE_CLOSE).clicked() {
            request = Some(json!({"action": "close"}));
        }
        egui::ScrollArea::vertical()
            .id_salt("activity-archive-rows")
            .max_height(200.0)
            .show(ui, |ui| {
                for row in open.rows.iter().take(ARCHIVE_PANEL_ROWS) {
                    ui.label(format!(
                        "{} · #{} · {} · {}",
                        row.seq, row.author, row.method, row.outcome
                    ));
                }
            });
        if open.rows.len() > ARCHIVE_PANEL_ROWS {
            ui.label(tr!(
                "ed-activity-panel-archive-more",
                "{ $more } more rows are not shown here.",
                more = open.rows.len() - ARCHIVE_PANEL_ROWS
            ));
        }
    }
    let frame = ui.ctx().cumulative_frame_nr();
    let mut panel = world.remove_resource::<ActivityPanel>().unwrap_or_default();
    if let Some(params) = request
        && panel.archive_action != Some(frame)
    {
        panel.archive_action = Some(frame);
        panel.archive_error = archive::archive(world, &params).err().map(|error| error.message);
    }
    if let Some(error) = panel.archive_error.as_deref() {
        ui.colored_label(crate::theme::tokens(world).error, error);
    }
    world.insert_resource(panel);
}

/// Frames after which the panel forgets its remembered offsets (a time zone change is picked up).
const OFFSET_CACHE_FRAMES: u64 = 300;

/// The local UTC offset at `unix_ms`, with `cache` keeping one answer per quarter hour (zone
/// changes fall on quarter hours of UTC). 0 (UTC) when the OS cannot tell.
fn row_offset(cache: &mut std::collections::HashMap<i64, i32>, unix_ms: u64) -> i32 {
    row_offset_with(cache, unix_ms, regia_platform::local_utc_offset_seconds)
}

/// [`row_offset`] with the OS answer injected.
fn row_offset_with(
    cache: &mut std::collections::HashMap<i64, i32>,
    unix_ms: u64,
    os_offset: impl Fn(i64) -> Option<i32>,
) -> i32 {
    let secs = i64::try_from(unix_ms / 1000).unwrap_or(0);
    *cache
        .entry(secs.div_euclid(900))
        .or_insert_with_key(|bucket| os_offset(bucket * 900).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use serde_json::json;

    /// ADR-8586: a row shows `HH:MM:SS` local time, the tooltip the full timestamp.
    #[test]
    fn activity_rows_show_wall_time_not_epoch_milliseconds() {
        // 1794880193750 ms = 2026-11-17 01:49:53.750 UTC.
        assert_eq!(
            super::wall_time(1_794_880_193_750, 0),
            (
                "01:49:53".to_owned(),
                "2026-11-17 01:49:53.750 UTC+00:00".to_owned()
            )
        );
        assert_eq!(
            super::wall_time(1_794_880_193_750, -5 * 3600),
            (
                "20:49:53".to_owned(),
                "2026-11-16 20:49:53.750 UTC-05:00".to_owned()
            )
        );
        assert_eq!(super::wall_time(1_794_880_193_750, 5 * 3600 + 1800).0, "07:19:53");
        assert_eq!(super::wall_time(0, 0).1, "1970-01-01 00:00:00.000 UTC+00:00");
    }

    /// KI-ED-070: each row gets the offset in force at its own instant (before, one offset, the
    /// current one, served every row), and an instant's quarter hour asks the OS once.
    #[test]
    fn activity_rows_use_the_offset_of_their_own_instant() {
        // A zone that is UTC-5 before 2026-03-08T07:00Z and UTC-4 after it.
        let change = 1_772_953_200_i64;
        let zone = |secs: i64| Some(if secs < change { -5 * 3600 } else { -4 * 3600 });
        let calls = std::cell::Cell::new(0);
        let counted = |secs: i64| {
            calls.set(calls.get() + 1);
            zone(secs)
        };
        let mut cache = std::collections::HashMap::new();
        let winter = super::row_offset_with(&mut cache, 1_768_000_000_000, counted);
        let summer = super::row_offset_with(&mut cache, 1_784_000_000_000, counted);
        assert_eq!((winter, summer), (-5 * 3600, -4 * 3600));
        let again = super::row_offset_with(&mut cache, 1_768_000_000_500, counted);
        assert_eq!(again, winter);
        assert_eq!(calls.get(), 2, "the same quarter hour is answered from the cache");
        assert_eq!(
            super::row_offset_with(&mut cache, 0, |_| None),
            0,
            "UTC when the OS cannot tell"
        );
    }

    #[test]
    fn activity_panel_agent_contract_exists() {
        let mut world = World::new();
        crate::agent_ext::install(&mut world);
        let methods = crate::agent_ext::all_methods();
        let (_, activity) = methods
            .iter()
            .find(|(schema, _)| schema.name == "editor.activity")
            .expect("missing editor.activity");
        assert_eq!(
            activity(&mut world, &json!({"since": 0})).expect("activity")["entries"],
            json!([])
        );
    }

    #[test]
    fn activity_panel_reads_existing_audit_and_skips_malformed_rows() {
        let root = regia_test_utils::unique_temp_dir("review-activity-log");
        std::fs::create_dir_all(&root).expect("directory");
        let path = root.join("audit.jsonl");
        let mut bytes =
            br#"{"method":"editor.spawn","client":"Earlier connection","unix_ms":1,"outcome":"ok"}
not json
"#
            .to_vec();
        bytes.extend_from_slice(&[0xff, b'\n']);
        bytes.extend_from_slice(
            br#"{"method":"editor.set_property","client":"","unix_ms":2,"outcome":"ok"}
"#,
        );
        std::fs::write(&path, bytes).expect("audit fixture");
        let mut world = World::new();
        world.insert_resource(regia_agent::AuditLog::open(path));
        super::install(&mut world);
        let rows = super::activity(&mut world, &json!({})).expect("history");
        assert_eq!(rows["entries"].as_array().expect("rows").len(), 2);
        assert_eq!(rows["entries"][0]["who"], "Earlier connection");
        assert_eq!(rows["entries"][1]["who"], "Agent");
        assert_eq!(rows["entries"][1]["method"], "editor.set_property");
        assert_eq!(rows["entries"][1]["entities"], json!([]));
        drop(world);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    /// KI-ED-119 (ADR-10216): rows written with targets give the earlier connection's entries their
    /// entity and asset targets after a restart; a row from before has none.
    #[test]
    fn activity_panel_reads_the_targets_audit_rows_carry() {
        let root = regia_test_utils::unique_temp_dir("review-activity-targets");
        std::fs::create_dir_all(&root).expect("directory");
        let path = root.join("audit.jsonl");
        std::fs::write(
            &path,
            "{\"method\":\"editor.set_property\",\"client\":\"Earlier\",\"unix_ms\":1,\"outcome\":\"ok\",\"entities\":[7,5],\"assets\":[\"assets/a.ron\",\"/etc/passwd\"]}\n{\"method\":\"editor.spawn\",\"client\":\"Old\",\"unix_ms\":2,\"outcome\":\"ok\"}\n",
        )
        .expect("audit fixture");
        let mut world = World::new();
        world.insert_resource(regia_agent::AuditLog::open(path));
        super::install(&mut world);
        let rows = super::activity(&mut world, &json!({})).expect("history");
        assert_eq!(rows["entries"][0]["entities"], json!([7, 5]), "{rows}");
        assert_eq!(rows["entries"][0]["assets"], json!(["assets/a.ron"]), "{rows}");
        assert_eq!(rows["entries"][1]["entities"], json!([]), "{rows}");
        drop(world);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn activity_panel_loads_audit_after_agent_plugin_finishes() {
        let mut agent = crate::review_notes::acceptance::Agent::with_history(
            "{\"method\":\"editor.spawn\",\"client\":\"Previous session\",\"unix_ms\":1,\"outcome\":\"ok\"}\n",
        );
        let rows = agent.call("editor.activity", json!({}));
        assert_eq!(rows["entries"][0]["who"], "Previous session");
        super::install(agent.app.world_mut());
        let rows = agent.call("editor.activity", json!({"method":"editor.spawn"}));
        assert_eq!(
            rows["entries"].as_array().expect("rows").len(),
            1,
            "history loads once"
        );
    }

    #[test]
    fn activity_panel_cursor_filters_and_level_switch_keep_session_edits() {
        use crate::command::{EditorCommand, SetTransform, UndoStack};
        let mut agent = crate::review_notes::acceptance::Agent::new();
        let bits = agent.call("editor.spawn", json!({"name":"Target"}))["entity"]
            .as_u64()
            .expect("entity");
        let world = agent.app.world_mut();
        let entity = crate::command::resolve_entity(world, bits).expect("entity");
        let mut edit = SetTransform::capture(
            world,
            entity,
            regia_scene::prelude::Transform::from_translation(glam::Vec3::X),
        );
        edit.apply(world);
        world.resource_mut::<UndoStack>().push(Box::new(edit));
        let before = super::activity(world, &json!({"source":"user"})).expect("history");
        assert_eq!(before["entries"].as_array().expect("rows").len(), 1);
        super::retain_commands(world);
        world.insert_resource(UndoStack::new());
        assert_eq!(
            super::activity(world, &json!({"source":"user"})).expect("retained"),
            before
        );
        assert_eq!(
            super::activity(world, &json!({"since":before["next"],"source":"user"})).expect("cursor")["entries"],
            json!([])
        );
        for params in [
            json!({"since":-1}),
            json!({"source":"invalid"}),
            json!({"method":false}),
        ] {
            let error = agent
                .try_call("editor.activity", params)
                .expect_err("invalid filter");
            assert_eq!(error.data.expect("error data")["code"], "activity_filter");
        }
    }

    #[test]
    fn activity_panel_user_spawn_records_targets_through_undo_and_redo() {
        use crate::command::{EditorCommand, SpawnEntities, UndoStack};
        let mut agent = crate::review_notes::acceptance::Agent::new();
        let world = agent.app.world_mut();
        let mut command = SpawnEntities::new_entity(
            world,
            regia_core::id::Guid::from_u128(42),
            "User item",
            Default::default(),
        )
        .expect("command");
        command.apply(world);
        let entity = world
            .query::<(Entity, &regia_scene::prelude::EntityGuid)>()
            .iter(world)
            .find_map(|(entity, guid)| (guid.0 == regia_core::id::Guid::from_u128(42)).then_some(entity))
            .expect("created");
        world.resource_mut::<UndoStack>().push(Box::new(command));
        let rows = super::activity(world, &json!({"source":"user"})).expect("history");
        assert_eq!(rows["entries"][0]["entities"], json!([entity.to_bits()]));
        assert!(crate::command::undo_world(world));
        assert!(crate::command::resolve_entity(world, entity.to_bits()).is_none());
        assert!(crate::command::redo_world(world));
        assert!(crate::command::resolve_entity(world, entity.to_bits()).is_some());
        let rows = super::activity(world, &json!({"source":"user"})).expect("history");
        assert_eq!(rows["entries"].as_array().expect("rows").len(), 3);
        assert_eq!(rows["entries"][2]["entities"], json!([entity.to_bits()]));
    }

    fn us_transition(month: u8, week: u8) -> regia_core::windows_tz::WindowsDstTransition {
        regia_core::windows_tz::WindowsDstTransition::nth_weekday(month, week, 0, 2, 0).expect("transition")
    }

    fn us_rules(
        daylight_month: u8,
        daylight_week: u8,
        standard_month: u8,
        standard_week: u8,
    ) -> regia_core::windows_tz::WindowsZoneRules {
        regia_core::windows_tz::WindowsZoneRules::try_new(
            300,
            0,
            -60,
            Some(us_transition(standard_month, standard_week)),
            Some(us_transition(daylight_month, daylight_week)),
        )
        .expect("rules")
    }

    /// KI-ED-070: an activity row from before a Windows rules change shows that year's offset.
    /// 2006-03-15 17:00:00Z is 12:00 EST. The post-2007 rule would show 13:00 EDT.
    #[test]
    fn kib_windows_historical_tz_activity_row_shows_the_years_offset() {
        let through_2006 = us_rules(4, 1, 10, 5);
        let from_2007 = us_rules(3, 2, 11, 1);
        let history = regia_core::windows_tz::WindowsZoneHistory::from_years(
            [(2006, through_2006), (2007, from_2007)],
            from_2007,
        );
        let march_2006 = 1_142_442_000_u64;
        let offset = history.offset_seconds(i64::try_from(march_2006).expect("secs"));
        assert_eq!(
            super::wall_time(march_2006 * 1000, offset),
            (
                "12:00:00".to_owned(),
                "2006-03-15 12:00:00.000 UTC-05:00".to_owned()
            )
        );
        let march_2007 = 1_173_978_000_u64;
        let offset = history.offset_seconds(i64::try_from(march_2007).expect("secs"));
        assert_eq!(
            super::wall_time(march_2007 * 1000, offset),
            (
                "13:00:00".to_owned(),
                "2007-03-15 13:00:00.000 UTC-04:00".to_owned()
            )
        );
    }

    /// A year with no rule of its own rolls back to the fallback offset on the row.
    #[test]
    fn kib_windows_historical_tz_activity_row_rolls_back_when_the_year_is_refused() {
        let through_2006 = us_rules(4, 1, 10, 5);
        let fallback =
            regia_core::windows_tz::WindowsZoneRules::try_new(300, 0, 0, None, None).expect("fallback");
        let history =
            regia_core::windows_tz::WindowsZoneHistory::from_years([(2006, through_2006)], fallback);
        // 2007 is outside the table, so it clamps to 2006: July is daylight, 16:00Z is 12:00 EDT.
        let july_2007 = 1_184_515_200_u64;
        let offset = history.offset_seconds(i64::try_from(july_2007).expect("secs"));
        assert_eq!(super::wall_time(july_2007 * 1000, offset).0, "12:00:00");
        // A hole inside the table refuses that year and shows the fallback standard offset.
        let history = regia_core::windows_tz::WindowsZoneHistory::from_years(
            [(2006, through_2006), (2008, us_rules(3, 2, 11, 1))],
            fallback,
        );
        let offset = history.offset_seconds(i64::try_from(july_2007).expect("secs"));
        assert_eq!(
            super::wall_time(july_2007 * 1000, offset),
            (
                "11:00:00".to_owned(),
                "2007-07-15 11:00:00.000 UTC-05:00".to_owned()
            )
        );
    }
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;
    use crate::selection::Selection;

    #[test]
    fn activity_panel_target_selection_is_keyboard_operable() {
        let mut agent = crate::review_notes::acceptance::Agent::new();
        let bits = agent.call("editor.spawn", json!({"name":"Activity target"}))["entity"]
            .as_u64()
            .expect("entity");
        let target = crate::command::resolve_entity(agent.app.world(), bits).expect("target");
        agent.app.world_mut().resource_mut::<Selection>().clear();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let draw = |world: &mut World, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 700.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| panel(ui, world));
                },
            );
            output.textures_delta.clear();
            let update = output.platform_output.accesskit_update.expect("accessible tree");
            assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
            update
                .nodes
                .iter()
                .find(|(id, _)| *id == update.focus)
                .and_then(|(_, node)| node.label())
                .unwrap_or_default()
                .to_owned()
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        draw(agent.app.world_mut(), vec![]);
        let mut reached = false;
        for _ in 0..14 {
            let focused = draw(agent.app.world_mut(), vec![key(egui::Key::Tab)]);
            if focused == format!("Select entity {bits}") {
                reached = true;
                draw(agent.app.world_mut(), vec![key(egui::Key::Enter)]);
                break;
            }
        }
        assert!(reached, "Tab reaches the named target button");
        assert_eq!(agent.app.world().resource::<Selection>().primary(), Some(target));
    }

    /// COL-04 / VCS-11: the Activity panel lists session archives, Tab reaches a named Open archive
    /// button, Enter opens it (the same state `editor.collab_archive` reads), its rows show, and
    /// Close archive closes it. Nothing reaches the undo stack.
    #[test]
    fn activity_panel_opens_a_session_archive_by_keyboard() {
        use crate::collab::coedit::files;
        use crate::collab::coedit::host::LogRow;
        let mut agent = crate::review_notes::acceptance::Agent::new();
        let project = regia_test_utils::unique_temp_dir("activity-archive");
        let header = files::ExportHeader {
            format_version: files::COLLAB_SESSION_LOG_FORMAT_VERSION,
            kind: files::EXPORT_KIND.to_owned(),
            epoch: 41,
            project: "p".into(),
            level: "levels/yard.level.ron".into(),
            seq: 1,
            first: Some(1),
            rows: 1,
        };
        let rows = [LogRow {
            seq: 1,
            author: 3,
            method: "editor.reparent".into(),
            affected: vec![],
            outcome: "committed".into(),
            undo_of: None,
        }];
        let path = files::export_path(&project, 41);
        std::fs::create_dir_all(path.parent().expect("sessions")).expect("sessions dir");
        std::fs::write(&path, files::format_export(&header, &rows)).expect("archive");
        agent
            .app
            .world_mut()
            .insert_resource(crate::agent_ext::EditorProject {
                root: Some(project.clone()),
            });
        let undo_before = agent.app.world().resource::<UndoStack>().revision();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let draw = |world: &mut World, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| panel(ui, world));
                },
            );
            output.textures_delta.clear();
            let update = output.platform_output.accesskit_update.expect("accessible tree");
            assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
            let focused = update
                .nodes
                .iter()
                .find(|(id, _)| *id == update.focus)
                .and_then(|(_, node)| node.label())
                .unwrap_or_default()
                .to_owned();
            let texts: Vec<String> = update
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label().or_else(|| node.value()).map(str::to_owned))
                .collect();
            (focused, texts)
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let tab_to = |world: &mut World, label: &str| {
            for _ in 0..24 {
                let (focused, _) = draw(world, vec![key(egui::Key::Tab)]);
                if focused == label {
                    return true;
                }
            }
            false
        };
        draw(agent.app.world_mut(), vec![]);
        assert!(
            tab_to(agent.app.world_mut(), "Open archive 41"),
            "Tab reaches the named Open archive button"
        );
        draw(agent.app.world_mut(), vec![key(egui::Key::Enter)]);
        let (_, texts) = draw(agent.app.world_mut(), vec![]);
        assert!(
            texts.iter().any(|text| text.contains("editor.reparent")),
            "the archive's rows show: {texts:?}"
        );
        let page = agent.call("editor.collab_archive", json!({"action": "rows"}));
        assert_eq!(page["epoch"], json!(41), "{page}");
        assert_eq!(page["rows"][0]["author"], json!(3), "{page}");
        assert!(
            tab_to(agent.app.world_mut(), "Close archive"),
            "Tab reaches Close archive"
        );
        draw(agent.app.world_mut(), vec![key(egui::Key::Enter)]);
        let closed = agent
            .try_call("editor.collab_archive", json!({"action": "rows"}))
            .expect_err("closed");
        assert_eq!(closed.data.expect("data")["code"], "collab_archive_closed");
        assert_eq!(
            agent.app.world().resource::<UndoStack>().revision(),
            undo_before,
            "opening an archive is view state"
        );
        std::fs::remove_dir_all(project).ok();
    }

    #[test]
    fn activity_panel_same_clock_tick_keeps_call_and_edit_order() {
        use crate::command::{EditorCommand, SetTransform};
        let mut agent = crate::review_notes::acceptance::Agent::new();
        let bits = agent.call("editor.spawn", json!({"name":"Target"}))["entity"]
            .as_u64()
            .expect("entity");
        let world = agent.app.world_mut();
        let entity = crate::command::resolve_entity(world, bits).expect("entity");
        let mut edit = SetTransform::capture(
            world,
            entity,
            regia_scene::prelude::Transform::from_translation(glam::Vec3::X),
        );
        edit.apply(world);
        world.resource_mut::<UndoStack>().push(Box::new(edit));
        // Force all displayed clocks equal; sequence order must be unchanged.
        for entry in &mut world.resource_mut::<ActivityPanel>().entries {
            entry.unix_ms = 42;
        }
        for entry in &mut world.resource_mut::<UndoStack>().activity.entries {
            entry.unix_ms = 42;
        }
        let rows = activity(world, &json!({})).expect("activity");
        let entries = rows["entries"].as_array().expect("rows");
        assert_eq!(entries[entries.len() - 2]["source"], "agent");
        assert_eq!(entries[entries.len() - 1]["source"], "user");
    }
}
