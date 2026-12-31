// SPDX-License-Identifier: MPL-2.0
//! Logic graphs (`docs/specs/102-logic-graph.md`, phase 1): designer-facing event → condition →
//! action rules, authored as `.logic.ron` ([`LogicGraphDef`], format version 1) and compiled into a
//! small rule interpreter ([`LogicGraph`]). "Logic Graph" is the working product name (owner
//! decision 1 is open).
//!
//! # How the pieces fit
//!
//! An entity carries one [`LogicGraph`] (compiled against the [`crate::BtTaskRegistry`]), usually a
//! [`crate::Blackboard`] (the entity scope; the graph's `local/` scope lives inside the graph) and a
//! [`LogicInbox`] that gameplay code, other graphs (`logic::EmitEvent`) and the agent (`logic.emit`)
//! push named events to. Each `FixedUpdate` [`crate::AiPlugin`] ticks every graph after the state
//! trees, sharing the [`crate::AiTickBudget`], and writes a reflected [`LogicGraphStatus`] next to it.
//! [`LogicAuthority`] decides whether a peer runs sim actions (always, offline).
//!
//! See `book/agents/logic-graph.md` and `docs/formats/logic-ron.md`.

#[cfg(test)]
mod debug_tests;
mod def;
#[cfg(test)]
#[path = "event_scope/tests.rs"]
mod event_scope_tests;
#[cfg(test)]
mod p3_tests;
#[cfg(test)]
mod release_debug_tests;
mod reload;
mod runtime;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod trace_tests;
#[cfg(test)]
mod v2_tests;

pub use def::{
    ActionDef, Binding, EntityVarDef, LOGIC_FORMAT_VERSION, LocalDef, LogicCommentFrame, LogicEvent,
    LogicGraphDef, LogicGraphError, LogicReroute, MAX_ACTIONS_PER_RULE, MAX_LOCALS, MAX_RULES,
    MAX_SET_ENTRIES, MAX_WORLD_BOARDS, RuleDef, WorldVarDef, input_action_event, logic_migration_sources,
    logic_schema_fingerprint, net_message_event, sequence_marker_event,
};
pub use reload::{LogicReloadRecord, LogicReloads, MAX_LOGIC_RELOAD_LOG};
pub use runtime::{
    BUILTIN_TASKS, EVENT_KEYS, LogicGraph, LogicReloadOutcome, MAX_PENDING_EVENTS, MAX_STATUS_LOCALS,
    MAX_TRACE_ENTRIES,
};
// The debugger's scope reads (ADR-8021).
pub use runtime::LogicScopeView;
// Logic authored on prefab and level entities (P-165, ADR-8566).
mod graph_ref;
pub use graph_ref::{
    LOGIC_GRAPH_REF_FORMAT_VERSION, LogicGraphRef, LogicGraphRefError, LogicGraphRefLoads,
    LogicGraphRefRecord, LogicLocalOverride, LogicOverrideValue, MAX_LOGIC_GRAPH_REF_LOG,
    logic_graph_ref_migration_sources, logic_graph_ref_schema_fingerprint,
};
// The sequencer and audio actions' palette templates (spec 102 § 13 P3, ADR-10294).
mod integrations;
pub(crate) use graph_ref::{attach_logic_graph_refs, reload_changed_logic_files};
pub use integrations::{ENGINE_TASKS, INTEGRATION_ACTIONS, LogicActionTemplate, integration_action};
pub(crate) use integrations::{integration_stub_registry, known_task_registry};
// Node docs and rule sentences (spec 143 § 4.3).
mod docs;
pub use docs::{
    UNDOCUMENTED_CATEGORY, check_param, engine_task_doc, engine_task_docs, rule_sentence, task_category,
    task_label,
};
// The scene entity reference action (ADR-14363).
mod resolve_entity;
pub use resolve_entity::{
    MAX_RESOLVE_WARNINGS, RESOLVE_ENTITY_TASK, ResolveEntity, ResolveEntityWarnings, entity_by_guid,
    register_resolve_entity,
};
// Ejected graphs: compiled metadata and the program seam (spec 143 § 4.5, ADR-15407).
#[cfg(feature = "logic-eject")]
pub use runtime::compiled;
pub use runtime::{
    LogicKey, LogicProgram, LogicProgramDef, LogicScope, LogicScopes, LogicSetOp, LogicStep, LogicTasks,
    StepResult,
};

/// Everything a module written by `regia logic eject` names (spec 143 § 4.5): the generated module
/// imports this module whole, so its own item names never meet any other engine name.
pub mod ejected {
    pub use super::runtime::{
        LogicKey, LogicProgram, LogicProgramDef, LogicScope, LogicScopes, LogicSetOp, LogicStep, LogicTasks,
        StepResult, status, text_is,
    };
    pub use super::{LogicGraph, LogicGraphError};
    pub use crate::blackboard::BbValue;
    pub use crate::state_tree::Literal;
    pub use crate::task::{BtContext, BtStatus, BtTask};
    pub use crate::tree::BtTaskRegistry;
}

use regia_app::prelude::*;
use regia_ecs::ecs::entity_disabling::Disabled;
use regia_scene::layers::LayerParked;

use std::collections::BTreeMap;

use crate::blackboard::{BbValue, Blackboard, assign_value};
use crate::task::BtContext;

/// Named events waiting for the entity's [`LogicGraph`]. The tick system moves everything pushed
/// here into the graph at the start of its tick, in order (at most `MAX_PENDING_EVENTS` per tick; the
/// oldest overflow is dropped with an `inbox_overflow` trace line). Events pushed during a tick are
/// delivered on the next one. While nothing drains it (the graph is paused, the entity is disabled or
/// parked, or it has no graph) it keeps the newest `MAX_PENDING_EVENTS`. Reflected, so an agent can also append with `scene.set_property`.
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct LogicInbox {
    /// Event names, oldest first.
    pub events: Vec<String>,
    /// The payloads of the events that carry one, as `(index into events, payload)` pairs in index
    /// order; an event without a pair has an empty payload. Rules read a payload through the
    /// read-only `event/` scope (`event/other`, `event/amount`, `event/value`, `event/name`).
    #[reflect(default)]
    pub payloads: Vec<(usize, LogicEventPayload)>,
}

impl LogicInbox {
    /// Appends an event.
    pub fn push(&mut self, name: impl Into<String>) {
        self.events.push(name.into());
    }

    /// Appends an event with a payload (a trigger's `other` party, a pickup's `amount`, ...).
    pub fn push_with(&mut self, name: impl Into<String>, payload: LogicEventPayload) {
        self.payloads.push((self.events.len(), payload));
        self.events.push(name.into());
    }

    /// The payload of event `index`, if it has one.
    pub fn payload(&self, index: usize) -> Option<&LogicEventPayload> {
        self.payloads.iter().find(|(i, _)| *i == index).map(|(_, p)| p)
    }
}

/// What an event carries besides its name, read by rules through the `event/` scope (spec 143
/// § 4.3): `event/other` is `other` (the event's other party: the entity that entered a trigger,
/// picked up an item, dealt the damage), `event/amount` is `amount`, `event/value` is `value`, and
/// `event/name` is the event's name. A key whose field is `None` is unset.
#[derive(Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Default)]
pub struct LogicEventPayload {
    /// The event's other party.
    pub other: Option<Entity>,
    /// A quantity (score, damage, items).
    pub amount: Option<BbValue>,
    /// Any other value the event names.
    pub value: Option<BbValue>,
}

impl LogicEventPayload {
    /// A payload naming only the other party.
    #[must_use]
    pub fn other(entity: Entity) -> Self {
        Self {
            other: Some(entity),
            ..Self::default()
        }
    }
}

/// The named world blackboards graphs share (spec 102 § 5, phase 3): `world/<name>/key` in a graph
/// that declares `<name>` in its `world:` list reads and writes `boards[name]`. A graph creates its
/// declared boards on its first tick; the boards live as long as the world (a level), not a graph.
/// Reflected, so an agent can read it as a resource; `logic.world` reads and writes it too.
#[derive(Resource, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Resource, Default)]
pub struct LogicWorldBlackboards {
    /// Board name → board.
    pub boards: BTreeMap<String, Blackboard>,
}

impl LogicWorldBlackboards {
    /// The board `name`, if any graph declared it or a host created it.
    pub fn get(&self, name: &str) -> Option<&Blackboard> {
        self.boards.get(name)
    }

    /// The board `name`, created empty when missing (a host seeding a value before any graph runs).
    pub fn board_mut(&mut self, name: &str) -> &mut Blackboard {
        self.boards.entry(name.to_string()).or_default()
    }
}

/// Whether this peer is the authority for a graph entity (spec 102 § 8). A peer without authority
/// still ticks its graphs but skips sim actions (the built-in actions and every task not marked
/// presentation with `BtTaskRegistry::mark_presentation`). Without the resource, or with the
/// default, every graph is authoritative (the offline case); the umbrella crate's net wiring
/// installs a check built on `NetRole`.
#[derive(Resource, Clone, Copy)]
pub struct LogicAuthority(pub fn(Entity, &World) -> bool);

impl Default for LogicAuthority {
    fn default() -> Self {
        Self(|_, _| true)
    }
}

impl std::fmt::Debug for LogicAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LogicAuthority(..)")
    }
}

/// Debug controls for a [`LogicGraph`] (spec 102 § 9, phase 4): rules named in `disabled` never
/// match; a fire of a rule in `pause_on_rule`, or an inbox event named in `pause_on_event`, pauses
/// the graph at the end of that tick (resume with `logic.control resume`, advance one tick with
/// `step`). Applied by the tick system; never part of the asset. Present in every build profile, so
/// breakpoints pause a release-built game the editor launched (ADR-13195); a graph without the
/// component runs with empty lists.
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct LogicGraphDebug {
    /// Rule names that pause the graph at the end of the tick they fire in.
    pub pause_on_rule: Vec<String>,
    /// Inbox event names that pause the graph at the end of the tick they arrive in.
    pub pause_on_event: Vec<String>,
    /// Rule names that never match.
    pub disabled: Vec<String>,
}

/// One rule of a [`LogicGraphStatus`].
#[derive(Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Default)]
pub struct LogicRuleStatus {
    /// The rule name.
    pub name: String,
    /// How many times its actions started.
    pub fires: u64,
    /// How many times its event and condition matched (fires plus matches during a cooldown or
    /// while its chain was busy).
    pub matches: u64,
    /// The graph tick of the last fire (`None`: never).
    pub last_fired_tick: Option<u64>,
    /// Ticks until it may fire again.
    pub cooldown_remaining: u64,
    /// Its action chain is suspended on a running task.
    pub chain_busy: bool,
}

/// One local of a [`LogicGraphStatus`].
#[derive(Reflect, Debug, Clone, PartialEq)]
pub struct LogicLocalStatus {
    /// The local name (without `local/`).
    pub name: String,
    /// Its value.
    pub value: BbValue,
}

/// Which trace records a [`LogicGraphStatus::trace`] holds: runtime bookkeeping of the
/// change-checked refresh (the graph's [`LogicGraph::trace_id`] and [`LogicGraph::trace_total`] when
/// the lines were written). Not reflected or saved, never part of equality, and its `Debug` prints
/// no numbers (the identity differs from run to run).
#[derive(Clone, Copy, Default)]
pub struct LogicTraceMirror {
    id: u64,
    total: u64,
}

impl PartialEq for LogicTraceMirror {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for LogicTraceMirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LogicTraceMirror")
    }
}

/// Spare capacity a status trace line keeps, so a line that grows by a digit (`tick 999` to
/// `tick 1000`) still fits its buffer.
const LINE_HEADROOM: usize = 16;

/// The starting capacity of a status trace line: a typical line (`tick 1234: rule_matched <rule> on
/// timer:<rule> (cooldown 9)`) fits, so the buffers converge within the first ticks instead of
/// growing whenever a rotated buffer first meets a longer line.
const LINE_CAPACITY: usize = 96;

/// A reflected, read-only view of a logic graph after its last tick (spec 102 § 9), written next to
/// the [`LogicGraph`] by [`crate::AiPlugin`]. The refresh touches only what changed and overwrites
/// in place, so a steady graph reuses its strings and lists and allocates nothing, even while rules
/// fire and new trace lines arrive (spec 102 § 13 P4.3, ADR-7282).
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct LogicGraphStatus {
    /// Started and not paused.
    pub running: bool,
    /// Paused (`logic.control pause`).
    pub paused: bool,
    /// Graph ticks since the last start.
    pub ticks: u64,
    /// Rule evaluations in the last tick.
    pub evaluations: u32,
    /// Per rule, in declaration order.
    pub rules: Vec<LogicRuleStatus>,
    /// Locals in key order (at most `MAX_STATUS_LOCALS`).
    pub locals: Vec<LogicLocalStatus>,
    /// The declared world boards' entries as `<board>/<key>`, boards in declaration order, keys in
    /// key order (at most `MAX_STATUS_LOCALS` in all).
    pub world: Vec<LogicLocalStatus>,
    /// The recent trace, oldest first.
    pub trace: Vec<String>,
    /// Which graph trace records `trace` holds (bookkeeping of the in-place refresh; not reflected).
    #[reflect(ignore)]
    pub trace_mirror: LogicTraceMirror,
}

impl LogicGraphStatus {
    /// Snapshots `graph` (without its world boards: see [`LogicGraphStatus::of_in`]).
    pub fn of(graph: &LogicGraph) -> Self {
        let mut status = Self::default();
        status.copy_from(graph, None);
        status
    }

    /// Snapshots `graph` with the values of its declared world boards in `boards`.
    pub fn of_in(graph: &LogicGraph, boards: Option<&LogicWorldBlackboards>) -> Self {
        let mut status = Self::default();
        status.copy_from(graph, boards);
        status
    }

    /// Brings this status up to date with `graph`, touching only what changed: values are
    /// overwritten in place and only the trace lines added since the last refresh are formatted
    /// (into the buffers of the lines that dropped out).
    pub(crate) fn refresh(&mut self, graph: &LogicGraph, boards: Option<&LogicWorldBlackboards>) {
        self.copy_from(graph, boards);
    }

    fn copy_from(&mut self, graph: &LogicGraph, boards: Option<&LogicWorldBlackboards>) {
        self.running = graph.is_started() && !graph.is_paused();
        self.paused = graph.is_paused();
        self.ticks = graph.ticks();
        self.evaluations = graph.evaluations_last_tick();
        let same_rules = self.rules.len() == graph.rule_stats().count()
            && graph.rule_stats().zip(&self.rules).all(|(r, s)| r.0 == s.name);
        if !same_rules {
            self.rules = graph
                .rule_stats()
                .map(|r| LogicRuleStatus {
                    name: r.0.to_string(),
                    ..Default::default()
                })
                .collect();
        }
        for ((_, fires, matches, last, cooldown, busy), s) in graph.rule_stats().zip(&mut self.rules) {
            s.fires = fires;
            s.matches = matches;
            s.last_fired_tick = last;
            s.cooldown_remaining = cooldown;
            s.chain_busy = busy;
        }
        let locals = graph.locals().values.iter().take(MAX_STATUS_LOCALS);
        let same_names = self.locals.len() == locals.len()
            && locals.clone().zip(&self.locals).all(|((k, _), s)| *k == s.name);
        if same_names {
            for ((_, v), s) in locals.zip(&mut self.locals) {
                if s.value != *v {
                    assign_value(&mut s.value, v);
                }
            }
        } else {
            self.locals = locals
                .map(|(k, v)| LogicLocalStatus {
                    name: k.clone(),
                    value: v.clone(),
                })
                .collect();
        }
        // The world boards, change-checked like the locals.
        let world = graph
            .def()
            .world
            .iter()
            .filter_map(|name| Some((name, boards?.get(name)?)))
            .flat_map(|(name, board)| board.values.iter().map(move |(k, v)| (name, k, v)))
            .take(MAX_STATUS_LOCALS);
        let same_world = self.world.len() == world.clone().count()
            && world.clone().zip(&self.world).all(|((b, k, _), s)| {
                s.name.len() == b.len() + 1 + k.len()
                    && s.name.starts_with(b.as_str())
                    && s.name.ends_with(k.as_str())
                    && s.name.as_bytes().get(b.len()) == Some(&b'/')
            });
        if same_world {
            for ((_, _, v), s) in world.zip(&mut self.world) {
                if s.value != *v {
                    assign_value(&mut s.value, v);
                }
            }
        } else {
            self.world = world
                .map(|(b, k, v)| LogicLocalStatus {
                    name: format!("{b}/{k}"),
                    value: v.clone(),
                })
                .collect();
        }
        self.sync_trace(graph);
    }

    /// Mirrors the graph's trace into `trace`. The lines it already holds of the same trace stay;
    /// the ones that dropped out of the graph's ring rotate to the end and take the new lines'
    /// text, so a full ring costs one format per new record and no allocation.
    fn sync_trace(&mut self, graph: &LogicGraph) {
        let (id, total, len) = (graph.trace_id(), graph.trace_total(), graph.trace_len());
        let mirror = self.trace_mirror;
        let held = self.trace.len();
        if mirror.id == id && mirror.total == total && held == len {
            return;
        }
        // The status holds records `[mirror.total - held, mirror.total)`; the graph has
        // `[total - len, total)`. Keep the overlap, if this is the same trace and it moved forward.
        let mut kept = 0;
        if mirror.id == id && mirror.total <= total && held as u64 <= mirror.total && len as u64 <= total {
            let have_from = mirror.total - held as u64;
            let want_from = total - len as u64;
            if want_from >= have_from {
                let dropped = usize::try_from(want_from - have_from)
                    .unwrap_or(usize::MAX)
                    .min(held);
                self.trace.rotate_left(dropped);
                kept = (held - dropped).min(len);
            }
        }
        self.trace.truncate(len);
        self.trace
            .resize_with(len, || String::with_capacity(LINE_CAPACITY));
        for (i, line) in self.trace.iter_mut().enumerate().skip(kept) {
            line.clear();
            graph.write_trace_line(i, line);
            if line.capacity() - line.len() < LINE_HEADROOM {
                line.reserve(LINE_HEADROOM);
            }
        }
        self.trace_mirror = LogicTraceMirror { id, total };
    }
}

/// `FixedUpdate` (exclusive): ticks every [`LogicGraph`] with take-run-reinsert semantics, after
/// the state trees, moving each entity's [`LogicInbox`] into its graph first and refreshing its
/// [`LogicGraphStatus`] afterwards.
pub(crate) fn run_logic_graphs(
    world: &mut World,
    query: &mut QueryState<Entity, (With<LogicGraph>, Without<LayerParked>)>,
    waiting: &mut QueryState<(Entity, &mut LogicInbox), Undrained>,
    mut entities: Local<Vec<Entity>>,
) {
    tick_logic_graphs_with(world, query, &mut entities);
    cap_undrained_inboxes(world, waiting);
}

/// Entities whose inbox the tick does not drain.
type Undrained = Or<(With<LayerParked>, Without<LogicGraph>, With<Disabled>)>;

/// Caps the inboxes the tick system skips (see [`cap_waiting_inbox`]).
fn cap_undrained_inboxes(world: &mut World, waiting: &mut QueryState<(Entity, &mut LogicInbox), Undrained>) {
    for (entity, mut inbox) in waiting.iter_mut(world) {
        // Read through `Deref` first, so an inbox under the cap is not marked changed.
        if inbox.events.len() > MAX_PENDING_EVENTS {
            cap_waiting_inbox(entity, &mut inbox);
        }
    }
}

/// An inbox nothing drains keeps its newest [`MAX_PENDING_EVENTS`] events (as many as the graph's
/// own queue holds) with their payloads, so a host that goes on sending cannot grow it without end.
fn cap_waiting_inbox(entity: Entity, inbox: &mut LogicInbox) {
    let over = inbox.events.len().saturating_sub(MAX_PENDING_EVENTS);
    if over == 0 {
        return;
    }
    inbox.events.drain(..over);
    inbox
        .payloads
        .retain_mut(|(index, _)| match index.checked_sub(over) {
            Some(kept) => {
                *index = kept;
                true
            }
            None => false,
        });
    tracing::debug!(
        target: "regia_ai",
        ?entity,
        over,
        "logic inbox waiting with no graph to drain it is full; dropping its oldest events"
    );
}

/// One pass of [`run_logic_graphs`] with its own query and list, for a test that drives it by hand.
#[cfg(test)]
pub(crate) fn tick_logic_graphs(world: &mut World) {
    let mut query = world.query_filtered::<Entity, (With<LogicGraph>, Without<LayerParked>)>();
    tick_logic_graphs_with(world, &mut query, &mut Vec::new());
    let mut waiting = world.query_filtered::<(Entity, &mut LogicInbox), Undrained>();
    cap_undrained_inboxes(world, &mut waiting);
}

#[tracing::instrument(skip_all, target = "regia_ai", name = "logic_graph_tick")]
fn tick_logic_graphs_with(
    world: &mut World,
    query: &mut QueryState<Entity, (With<LogicGraph>, Without<LayerParked>)>,
    entities: &mut Vec<Entity>,
) {
    let step_dt = world
        .get_resource::<FixedTime>()
        .map_or(1.0 / 60.0, |fixed| fixed.step().as_secs_f32());
    entities.clear();
    entities.extend(query.iter(world));
    crate::agent_order::<LogicGraph>(world, entities);
    // With an `AiTickBudget` on, `entities` holds this step's graphs and each gets its accumulated time.
    let budget_dts = crate::tick_budget::plan_logic_graphs(world, entities);
    // Graphs compiled from new text wait in `LogicReloads` and swap in at the start of their
    // entity's tick, never in the middle of one (spec 102 § 7).
    let reloads_waiting = world
        .get_resource::<LogicReloads>()
        .is_some_and(|reloads| reloads.pending() > 0);
    let mut records = Vec::new();
    for (index, &entity) in entities.iter().enumerate() {
        let Ok(mut host) = world.get_entity_mut(entity) else {
            continue;
        };
        let Some(mut graph) = host.take::<LogicGraph>() else {
            continue;
        };
        let dt = budget_dts.get(index).copied().unwrap_or(step_dt);
        let steps = if step_dt > 0.0 {
            ((dt / step_dt).round() as u64).max(1)
        } else {
            1
        };
        match host.get::<LogicGraphDebug>() {
            Some(debug) => graph.set_debug(&debug.disabled, &debug.pause_on_rule, &debug.pause_on_event),
            None => graph.set_debug(&[], &[], &[]),
        }
        if graph.is_paused() && !graph.is_stepping() {
            let over = host
                .get::<LogicInbox>()
                .is_some_and(|inbox| inbox.events.len() > MAX_PENDING_EVENTS);
            if over && let Some(mut inbox) = host.get_mut::<LogicInbox>() {
                cap_waiting_inbox(entity, &mut inbox);
            }
        } else if let Some(mut inbox) = host.get_mut::<LogicInbox>() {
            let mut payloads = std::mem::take(&mut inbox.payloads);
            payloads.sort_by_key(|(i, _)| *i);
            let mut payloads = payloads.into_iter().peekable();
            for (index, event) in inbox.events.drain(..).enumerate() {
                // Pairs that point past `events` (a hand-edited inbox) are dropped with the rest.
                while payloads.next_if(|(i, _)| *i < index).is_some() {}
                match payloads.next_if(|(i, _)| *i == index) {
                    Some((_, payload)) => graph.send_event_with(event, payload),
                    None => graph.send_event(event),
                }
            }
        }
        let reload = if reloads_waiting {
            world
                .get_resource_mut::<LogicReloads>()
                .and_then(|mut reloads| reloads.take_for(entity))
        } else {
            None
        };
        let mut ctx = BtContext { world, entity, dt };
        if let Some((source, next)) = reload {
            let outcome = graph.reload(next, &mut ctx);
            records.push(LogicReloadRecord {
                entity,
                source,
                result: Ok(outcome),
            });
        }
        graph.tick(&mut ctx, steps);
        // A task may have despawned the entity or installed another graph on it: then this one is
        // dropped.
        // The world boards are lent out while the status refreshes (only for a graph that declares
        // any), so the status can read them next to its entity.
        let boards = if graph.def().world.is_empty() {
            None
        } else {
            world.remove_resource::<LogicWorldBlackboards>()
        };
        if let Ok(mut host) = world.get_entity_mut(entity)
            && !host.contains::<LogicGraph>()
        {
            match host.get_mut::<LogicGraphStatus>() {
                Some(mut status) => status.refresh(&graph, boards.as_ref()),
                None => {
                    host.insert(LogicGraphStatus::of_in(&graph, boards.as_ref()));
                }
            }
            host.insert(graph);
        }
        if let Some(boards) = boards {
            world.insert_resource(boards);
        }
    }
    crate::tick_budget::recycle_dts(world, budget_dts);
    if (reloads_waiting || !records.is_empty())
        && let Some(mut reloads) = world.remove_resource::<LogicReloads>()
    {
        for record in records {
            reloads.push_record(record);
        }
        // A graph queued for a despawned entity is dropped; one for a graph that did not tick
        // this step (deferred by the budget, parked) waits.
        reloads.retain_live(world);
        world.insert_resource(reloads);
    }
}
