// SPDX-License-Identifier: MPL-2.0
//! The program seam of a logic graph (spec 143 § 4.5): what an ejected graph is written against.
//!
//! A graph compiled from a definition interprets its rules. An ejected graph is the same
//! [`LogicGraph`] component with the same schedule (start, timers, watches, the inbox, priorities,
//! cooldowns, chains, the trace), but its conditions and action steps are Rust functions behind a
//! [`LogicProgram`]. The types here are the whole vocabulary of that generated code: a read view of
//! the scopes for conditions ([`LogicScopes`]), the context of one action step ([`LogicStep`]), the
//! instances of the actions that still run as registered tasks ([`LogicTasks`]) and the builder that
//! declares the schedule ([`LogicProgramDef`]).

use std::borrow::Cow;
use std::collections::BTreeMap;

use regia_app::prelude::*;

use super::{
    LogicGraph, LogicScope, LogicSetOp, Scopes, WriteKey, emit_named, entity_of, parse_key, publish_params,
    read_only_key, scoped_label, toggle_entity, write_key,
};
use crate::blackboard::{BbValue, Blackboard, assign_value};
use crate::logic::def::{
    ActionDef, EntityVarDef, LocalDef, LogicEvent, LogicGraphDef, LogicGraphError, RuleDef, WorldVarDef,
};
use crate::state_tree::{Condition, Literal};
use crate::task::{BtContext, BtStatus, BtTask};
use crate::tree::BtTaskRegistry;

/// What one action step returns: the status of the step, or the failure detail for the trace (the
/// chain stops on it exactly as on `Failure`).
pub type StepResult = Result<BtStatus, String>;

/// The rule bodies of an ejected graph. The [`LogicGraph`] built by [`LogicProgramDef::build`] keeps
/// the schedule and calls in here for each condition and each action step; `rule` is the rule's
/// index in declaration order and `action` the action's index in its rule.
pub trait LogicProgram: Send + Sync + 'static {
    /// Whether the condition of rule `rule` holds.
    fn condition(&self, rule: usize, scopes: &LogicScopes<'_>) -> bool;

    /// Runs action `action` of rule `rule` for one tick. `Ok(BtStatus::Running)` suspends the chain
    /// until the next tick.
    fn step(&mut self, rule: usize, action: usize, step: &mut LogicStep<'_>) -> StepResult;

    /// Called when action `action` of rule `rule` starts, and when a started action is abandoned
    /// (a restart or a reload): a program that holds task instances resets the action's task here.
    fn reset(&mut self, _rule: usize, _action: usize, _ctx: &mut BtContext<'_>) {}

    /// The stored task instance of a by-path action, for state transfer during a kept reload.
    /// Direct stateless calls return `None`. Rule indices refer to this program's declaration order.
    fn task_instance(&mut self, _rule: usize, _action: usize) -> Option<&mut Box<dyn BtTask>> {
        None
    }
}

/// `Success` when `ok`, else `Failure`.
#[must_use]
pub fn status(ok: bool) -> BtStatus {
    if ok { BtStatus::Success } else { BtStatus::Failure }
}

/// Whether `value` is the string `text` (the `Text` condition).
#[must_use]
pub fn text_is(value: Option<&BbValue>, text: &str) -> bool {
    matches!(value, Some(BbValue::String(s)) if s == text)
}

/// The blackboards a rule condition of an ejected graph reads. A scope with no board reads as empty.
pub struct LogicScopes<'a>(pub(super) Scopes<'a>);

impl<'a> LogicScopes<'a> {
    /// The graph's own locals (`local/<key>`).
    #[must_use]
    pub fn local(&self) -> &'a Blackboard {
        self.0.board(LogicScope::Local)
    }

    /// The blackboard of the entity that holds the graph (a bare key).
    #[must_use]
    pub fn entity(&self) -> &'a Blackboard {
        self.0.board(LogicScope::Entity)
    }

    /// The declared world blackboard at `index` of the graph's world list.
    #[must_use]
    pub fn world(&self, index: usize) -> &'a Blackboard {
        self.0.board(LogicScope::World(index))
    }

    /// The payload of the event being delivered (`event/<key>`).
    #[must_use]
    pub fn event(&self) -> &'a Blackboard {
        self.0.board(LogicScope::Event)
    }
}

/// The key a set step writes: where it lives and how the graph spelled it.
pub struct LogicKey<'k> {
    scope: LogicScope,
    key: Cow<'k, str>,
    path: Cow<'k, str>,
}

impl<'k> LogicKey<'k> {
    /// The key `key` of `scope`; `path` is the key as the graph wrote it (failure text names it).
    #[must_use]
    pub fn new(scope: LogicScope, key: &'k str, path: &'k str) -> Self {
        Self {
            scope,
            key: Cow::Borrowed(key),
            path: Cow::Borrowed(path),
        }
    }
}

/// The context of one action step of an ejected graph: the world, the graph entity, the scopes as
/// the action sees them (the `event/` scope is the payload the rule fired on) and the step's task
/// parameters.
pub struct LogicStep<'a> {
    pub(super) world: &'a mut World,
    pub(super) entity: Entity,
    pub(super) dt: f32,
    pub(super) locals: &'a mut Blackboard,
    pub(super) empty: &'a Blackboard,
    pub(super) event: &'a Blackboard,
    pub(super) names: &'a [String],
    pub(super) spare_names: &'a mut Vec<String>,
    /// The action's parameter slots, kept between runs; the first `filled` are this run's.
    pub(super) params: &'a mut Vec<(String, BbValue)>,
    pub(super) filled: usize,
}

/// The next parameter slot, named `key`. A slot keeps its buffers between runs, so a steady run
/// allocates nothing.
fn slot<'p>(params: &'p mut Vec<(String, BbValue)>, filled: &mut usize, key: &str) -> &'p mut BbValue {
    let index = *filled;
    if index >= params.len() {
        params.resize_with(index + 1, || (String::new(), BbValue::Bool(false)));
    }
    *filled = index + 1;
    let (name, value) = &mut params[index];
    if name != key {
        name.clear();
        name.push_str(key);
    }
    value
}

impl LogicStep<'_> {
    /// The entity that holds the graph.
    #[must_use]
    pub fn entity(&self) -> Entity {
        self.entity
    }

    /// The fixed time step, in seconds.
    #[must_use]
    pub fn dt(&self) -> f32 {
        self.dt
    }

    /// The world, for reads.
    #[must_use]
    pub fn world(&self) -> &World {
        self.world
    }

    /// The world, for the step's effect.
    pub fn world_mut(&mut self) -> &mut World {
        self.world
    }

    /// The task context of this step (what a registered task ticks with).
    pub fn ctx(&mut self) -> BtContext<'_> {
        BtContext {
            world: self.world,
            entity: self.entity,
            dt: self.dt,
        }
    }

    fn scopes(&self) -> Scopes<'_> {
        Scopes::of(
            self.locals,
            self.world,
            self.entity,
            self.names,
            self.event,
            self.empty,
        )
    }

    /// The value of `key` in `scope`, copied. `Err` when the key is not set.
    pub fn read(&self, scope: LogicScope, key: &str) -> Result<BbValue, String> {
        self.scopes()
            .board(scope)
            .get(key)
            .cloned()
            .ok_or_else(|| format!("{} is not set", scoped_label(scope, key, self.names)))
    }

    /// The key to write that `key` of `scope` holds as a string (a set step whose key is a
    /// blackboard reference). `Err` when the value is not a string, names no scope of the graph, or
    /// names the read-only `event/` scope.
    pub fn key_from(&self, scope: LogicScope, key: &str) -> Result<LogicKey<'static>, String> {
        let Some(BbValue::String(path)) = self.scopes().board(scope).get(key).cloned() else {
            return Err(format!(
                "key {} is not a string",
                scoped_label(scope, key, self.names)
            ));
        };
        let (to, k) =
            parse_key(&path, self.names).map_err(|_| format!("key {path:?} has an unknown scope"))?;
        if to == LogicScope::Event {
            return Err(read_only_key(&path));
        }
        let k = k.to_string();
        Ok(LogicKey {
            scope: to,
            key: Cow::Owned(k),
            path: Cow::Owned(path),
        })
    }

    /// The write of a `logic::SetBlackboard` step: applies `op` with `value` to `key`. `Increment`
    /// without a value adds 1.
    pub fn set(&mut self, key: &LogicKey<'_>, op: LogicSetOp, value: Option<&BbValue>) -> StepResult {
        let to = WriteKey {
            scope: key.scope,
            key: &key.key,
            path: &key.path,
        };
        write_key(self.locals, self.names, self.world, self.entity, to, op, value)?;
        Ok(BtStatus::Success)
    }

    /// The event name that `key` of `scope` holds (an emit step whose event is a blackboard
    /// reference). `Err` unless it is a non-empty string.
    pub fn event_name(&self, scope: LogicScope, key: &str) -> Result<String, String> {
        match self.scopes().board(scope).get(key) {
            Some(BbValue::String(name)) if !name.is_empty() => Ok(name.clone()),
            _ => Err(format!(
                "event {} is not a non-empty string",
                scoped_label(scope, key, self.names)
            )),
        }
    }

    /// The live entity that `key` of `scope` names (the `target` of an emit, enable or disable
    /// step). `Err` when the key is not set, is not an entity value, or the entity is gone.
    pub fn target(&self, scope: LogicScope, key: &str) -> Result<Entity, String> {
        let value = self.scopes().board(scope).get(key).cloned();
        entity_of(value, self.world, || scoped_label(scope, key, self.names))
    }

    /// The delivery of a `logic::EmitEvent` step: queues the event `name` in the inbox of `target`
    /// (delivered on its next tick).
    pub fn emit(&mut self, name: &str, target: Entity) -> StepResult {
        if name.is_empty() {
            return Err("event \"\" is not a non-empty string".to_string());
        }
        emit_named(self.spare_names, self.world, name, target)?;
        Ok(BtStatus::Success)
    }

    /// The effect of `logic::EnableEntity` (`enabled`) or `logic::DisableEntity` on `target`.
    pub fn enable(&mut self, target: Entity, enabled: bool) -> StepResult {
        toggle_entity(self.world, target, enabled)?;
        Ok(BtStatus::Success)
    }

    /// Adds the task parameter `key` with a literal flag. Parameters are added in the order the
    /// graph lists them (key order).
    pub fn param_bool(&mut self, key: &str, value: bool) {
        *slot(self.params, &mut self.filled, key) = BbValue::Bool(value);
    }

    /// Adds the task parameter `key` with a literal whole number.
    pub fn param_int(&mut self, key: &str, value: i64) {
        *slot(self.params, &mut self.filled, key) = BbValue::Int(value);
    }

    /// Adds the task parameter `key` with a literal number.
    pub fn param_float(&mut self, key: &str, value: f32) {
        *slot(self.params, &mut self.filled, key) = BbValue::Float(value);
    }

    /// Adds the task parameter `key` with a literal text.
    pub fn param_text(&mut self, key: &str, value: &str) {
        match slot(self.params, &mut self.filled, key) {
            BbValue::String(text) => {
                text.clear();
                text.push_str(value);
            }
            other => *other = BbValue::String(value.to_string()),
        }
    }

    /// Adds the task parameter `key` with the value of `from` in `scope`, read now. `Err` when
    /// `from` is not set.
    pub fn param_ref(&mut self, key: &str, scope: LogicScope, from: &str) -> Result<(), String> {
        let scopes = Scopes::of(
            self.locals,
            self.world,
            self.entity,
            self.names,
            self.event,
            self.empty,
        );
        let value = scopes
            .board(scope)
            .get(from)
            .ok_or_else(|| format!("{} is not set", scoped_label(scope, from, self.names)))?;
        assign_value(slot(self.params, &mut self.filled, key), value);
        Ok(())
    }

    /// The parameters added to this step so far, in order.
    #[must_use]
    pub fn params(&self) -> &[(String, BbValue)] {
        self.params.get(..self.filled).unwrap_or(&[])
    }

    /// The parameter `key` of this step.
    #[must_use]
    pub fn param(&self, key: &str) -> Option<&BbValue> {
        self.params().iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Copies the step's parameters onto the blackboard of the graph entity, as a task run with
    /// parameters does. A step that calls a function in place of its task calls this first.
    pub fn publish(&mut self) {
        let params = self.params.get(..self.filled).unwrap_or(&[]);
        publish_params(self.world, self.entity, params);
    }

    /// Ticks the registered task that `tasks` holds for action `action` of rule `rule`, handing it
    /// the step's parameters first (and copying them onto the entity blackboard) when there are any.
    pub fn run_task(&mut self, tasks: &mut LogicTasks, rule: usize, action: usize) -> StepResult {
        let Some(task) = tasks.get_mut(rule, action) else {
            return Err("the program holds no task for this action".to_string());
        };
        let params = self.params.get(..self.filled).unwrap_or(&[]);
        if !params.is_empty() {
            task.logic_params(params);
            publish_params(self.world, self.entity, params);
        }
        let mut ctx = BtContext {
            world: self.world,
            entity: self.entity,
            dt: self.dt,
        };
        Ok(task.tick(&mut ctx))
    }
}

/// The task instances of the actions an ejected graph still runs as registered tasks ("by path"):
/// one instance per action, constructed from the registry when the graph is built, so a multi-tick
/// task keeps its state between ticks exactly as in the interpreted graph.
#[derive(Default)]
pub struct LogicTasks {
    /// Sorted by (rule, action).
    tasks: Vec<(usize, usize, Box<dyn BtTask>)>,
}

impl LogicTasks {
    /// No tasks.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn find(&self, rule: usize, action: usize) -> Result<usize, usize> {
        self.tasks
            .binary_search_by_key(&(rule, action), |(r, a, _)| (*r, *a))
    }

    /// The stored instance of an action, for transferring its state during a kept graph reload.
    pub fn get_mut(&mut self, rule: usize, action: usize) -> Option<&mut Box<dyn BtTask>> {
        let at = self.find(rule, action).ok()?;
        self.tasks.get_mut(at).map(|(_, _, task)| task)
    }

    /// Constructs the task registered at `path` for action `action` of rule `rule`. `Err`
    /// ([`LogicGraphError::UnknownTask`], naming `rule_name`) when the registry has no such task.
    pub fn add(
        &mut self,
        registry: &BtTaskRegistry,
        rule: usize,
        rule_name: &str,
        action: usize,
        path: &str,
    ) -> Result<(), LogicGraphError> {
        let task = registry
            .construct(path)
            .ok_or_else(|| LogicGraphError::UnknownTask {
                rule: rule_name.to_string(),
                task: path.to_string(),
            })?;
        match self.find(rule, action) {
            Ok(at) => {
                if let Some(held) = self.tasks.get_mut(at) {
                    held.2 = task;
                }
            }
            Err(at) => self.tasks.insert(at, (rule, action, task)),
        }
        Ok(())
    }

    /// Resets the task of action `action` of rule `rule`, if the action has one (the body of
    /// [`LogicProgram::reset`]).
    pub fn reset(&mut self, rule: usize, action: usize, ctx: &mut BtContext<'_>) {
        if let Some(task) = self.get_mut(rule, action) {
            task.reset(ctx);
        }
    }
}

/// The schedule of an ejected graph, declared in code: its locals, boards and variables, then each
/// rule's event, priority, cooldown and action paths, in the graph's order. The conditions and the
/// action steps are the [`LogicProgram`] given to [`LogicProgramDef::build`].
pub struct LogicProgramDef {
    def: LogicGraphDef,
    reads_event: bool,
}

impl LogicProgramDef {
    /// An empty schedule whose timer jitter is seeded with `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut def = LogicGraphDef::new();
        def.seed = seed;
        Self {
            def,
            reads_event: false,
        }
    }

    /// The graph's description.
    pub fn description(&mut self, text: &str) {
        self.def.description = text.to_string();
    }

    /// Declares the local `name` with its default.
    pub fn local(&mut self, name: &str, default: Literal) {
        self.def.locals.push(LocalDef {
            name: name.to_string(),
            default,
        });
    }

    /// Declares the world blackboard `name`; `LogicScope::World` indexes the boards in this order.
    pub fn world_board(&mut self, name: &str) {
        self.def.world.push(name.to_string());
    }

    /// Declares the entity variable `name`, seeded with `default` when the graph starts.
    pub fn entity_var(&mut self, name: &str, default: Literal) {
        self.def.entity_vars.push(EntityVarDef {
            name: name.to_string(),
            default,
        });
    }

    /// Declares the variable `name` of the world blackboard `board`, seeded with `default` when the
    /// graph starts.
    pub fn world_var(&mut self, board: &str, name: &str, default: Literal) {
        self.def.world_vars.push(WorldVarDef {
            board: board.to_string(),
            name: name.to_string(),
            default,
        });
    }

    /// States that the program reads the `event/` scope, so each firing keeps a copy of its event's
    /// payload for the rule's actions.
    pub fn reads_event(&mut self) {
        self.reads_event = true;
    }

    fn rule(&mut self, name: &str, event: LogicEvent) {
        self.def.rules.push(RuleDef {
            name: name.to_string(),
            event,
            priority: 0,
            cooldown_ticks: 0,
            condition: Condition::Always,
            actions: Vec::new(),
        });
    }

    /// Declares the next rule, fired once when the graph starts.
    pub fn on_start(&mut self, name: &str) {
        self.rule(name, LogicEvent::Start);
    }

    /// Declares the next rule, fired every `every_ticks` ticks plus a seeded jitter of up to
    /// `jitter_ticks`.
    pub fn on_timer(&mut self, name: &str, every_ticks: u32, jitter_ticks: u32) {
        self.rule(
            name,
            LogicEvent::Timer {
                every_ticks,
                jitter_ticks,
            },
        );
    }

    /// Declares the next rule, fired when the scoped key `key` is written.
    pub fn on_changed(&mut self, name: &str, key: &str) {
        self.rule(name, LogicEvent::BlackboardChanged { key: key.to_string() });
    }

    /// Declares the next rule, fired by the entity event `event`.
    pub fn on_event(&mut self, name: &str, event: &str) {
        self.rule(name, LogicEvent::EntityEvent(event.to_string()));
    }

    /// Declares the next rule, fired by the marker `marker` of the sequence `sequence`.
    pub fn on_sequence_marker(&mut self, name: &str, sequence: &str, marker: &str) {
        self.rule(
            name,
            LogicEvent::OnSequenceMarker {
                sequence: sequence.to_string(),
                marker: marker.to_string(),
            },
        );
    }

    /// Declares the next rule, fired by the net message `message`.
    pub fn on_net_message(&mut self, name: &str, message: &str) {
        self.rule(
            name,
            LogicEvent::OnNetMessage {
                message: message.to_string(),
            },
        );
    }

    /// Declares the next rule, fired by the input action `action`.
    pub fn on_input_action(&mut self, name: &str, action: &str) {
        self.rule(
            name,
            LogicEvent::InputAction {
                action: action.to_string(),
            },
        );
    }

    /// Sets the priority of the rule declared last (higher runs first; ties run in declaration
    /// order).
    pub fn priority(&mut self, priority: i32) {
        if let Some(rule) = self.def.rules.last_mut() {
            rule.priority = priority;
        }
    }

    /// Sets the cooldown, in ticks, of the rule declared last.
    pub fn cooldown(&mut self, ticks: u32) {
        if let Some(rule) = self.def.rules.last_mut() {
            rule.cooldown_ticks = ticks;
        }
    }

    /// Adds an action to the rule declared last. `path` is the task path the trace names and the
    /// registry's presentation mark is read from; the action's step is the program's.
    pub fn action(&mut self, path: &str) {
        if let Some(rule) = self.def.rules.last_mut() {
            rule.actions.push(ActionDef {
                task: path.to_string(),
                set: BTreeMap::new(),
            });
        }
    }

    /// Builds the graph: the declared schedule, checked like any graph definition, driving
    /// `program`. Insert the result on an entity as a compiled graph would be.
    pub fn build(
        self,
        registry: &BtTaskRegistry,
        program: Box<dyn LogicProgram>,
    ) -> Result<LogicGraph, LogicGraphError> {
        LogicGraph::compile_inner(&self.def, registry, Some((program, self.reads_event)))
    }
}
