// SPDX-License-Identifier: MPL-2.0
//! The GOAP editor: one panel over a `.goap.ron` (`regia_ai::goap_asset::GoapDef`,
//! format `ai-goap` v1).
//!
//! The panel shows the fact table, the action list with each action's preconditions and effects as
//! chips, the goal list with each goal's conditions and weights, the runtime's validation error inline,
//! a "plan from state" preview, and, while the game plays, a live list of running agents (path, current
//! action, plan steps). The preview is a start state typed per fact, planned by the runtime planner, with
//! the steps, their costs and leaves, and the total cost. Every document edit is a [`GoapEdit`] snapshot
//! on the editor's shared [`UndoStack`], so `editor.undo` and Ctrl+Z revert it in order with level
//! edits.
//!
//! The editor never plans or validates by itself: validation is `GoapDef::validate`, the preview is
//! `GoapDef::compile_asset` and `Planner::plan`. An edit that would turn a valid document into an
//! invalid one is refused (`invalid_asset`, with the runtime's code); a document that is already
//! invalid (a file opened with an error) takes any edit, so it can be repaired. Saving an invalid
//! document is refused: the runtime would not load it. A saved file reaches running agents through the
//! asset hot reload (`GoapDefs`), which replans them on the next fixed step.
//!
//! Agent surface: `editor.goap_*` ([`agent`], `book/agents/goap-editor.md`).

pub mod agent;
pub mod panel;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use regia_ai::goap::{PlanError, PlanOptions};
use regia_ai::goap_asset::{
    GOAP_SUFFIX, GoapActionDef, GoapCmp, GoapCondDef, GoapDef, GoapDefError, GoapEffectDef, GoapFactDef,
    GoapFactKind, GoapGoalDef,
};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::command::{EditorCommand, UndoStack};
use crate::pie::PieSession;

/// The expansion budget of a preview search unless the request names one.
pub const PREVIEW_MAX_NODES: usize = 10_000;

/// The largest expansion budget a preview may ask for.
pub const MAX_PREVIEW_NODES: usize = 200_000;

/// Whether `path` names a `.goap.ron`.
#[must_use]
pub fn is_goap_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(GOAP_SUFFIX)
}

/// A small valid starting document: two facts, one action, one goal.
#[must_use]
pub fn starter() -> GoapDef {
    GoapDef {
        facts: vec![
            GoapFactDef {
                name: "has_tool".into(),
                kind: GoapFactKind::Bool,
            },
            GoapFactDef {
                name: "done".into(),
                kind: GoapFactKind::Bool,
            },
        ],
        actions: vec![GoapActionDef {
            name: "work".into(),
            cost: 1.0,
            requires: vec![GoapCondDef::Is("has_tool".into(), true)],
            effects: vec![GoapEffectDef::Set("done".into(), true)],
            leaf: None,
        }],
        goals: vec![GoapGoalDef {
            name: "finish".into(),
            priority: 1.0,
            conditions: vec![GoapCondDef::Is("done".into(), true)],
            weights: Default::default(),
        }],
        ..GoapDef::default()
    }
}

/// The problem that makes a document invalid: the runtime's first error, located.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GoapIssue {
    /// The runtime's error code (`GoapDefError::code`).
    pub code: String,
    /// The runtime's message.
    pub message: String,
    /// `fact`, `action` or `goal`: the list the error is about, when it names a row.
    pub section: Option<&'static str>,
    /// The row in that list.
    pub index: Option<usize>,
}

/// The runtime's verdict on `doc`: `None` when it compiles, else its first error, located.
#[must_use]
pub fn issue(doc: &GoapDef) -> Option<GoapIssue> {
    let error = doc.validate().err()?;
    let (section, index) = locate(doc, &error);
    Some(GoapIssue {
        code: error.code().to_string(),
        message: error.to_string(),
        section,
        index,
    })
}

fn locate(doc: &GoapDef, error: &GoapDefError) -> (Option<&'static str>, Option<usize>) {
    let action = |name: &str| doc.actions.iter().position(|a| a.name == name);
    let goal = |name: &str| doc.goals.iter().position(|g| g.name == name);
    // `action `x`` / `goal `x`` (an effects list adds ` effects`).
    let owner = |owner: &str| -> (Option<&'static str>, Option<usize>) {
        let name = owner.split('`').nth(1).unwrap_or_default();
        if owner.starts_with("action") {
            (Some("action"), action(name))
        } else if owner.starts_with("goal") {
            (Some("goal"), goal(name))
        } else {
            (None, None)
        }
    };
    // The second declaration of a repeated name is the one in the way.
    let second = |kind: &str, name: &str| -> Option<usize> {
        let names: Vec<&str> = match kind {
            "fact" => doc.facts.iter().map(|f| f.name.as_str()).collect(),
            "action" => doc.actions.iter().map(|a| a.name.as_str()).collect(),
            _ => doc.goals.iter().map(|g| g.name.as_str()).collect(),
        };
        names
            .iter()
            .enumerate()
            .filter(|(_, n)| **n == name)
            .nth(1)
            .map(|(i, _)| i)
    };
    match error {
        GoapDefError::UnknownFact { owner: o, .. }
        | GoapDefError::FactKindMismatch { owner: o, .. }
        | GoapDefError::Conflicting { owner: o, .. } => owner(o),
        GoapDefError::BadCost { action: a, .. } => (Some("action"), action(a)),
        GoapDefError::BadPriority { goal: g } | GoapDefError::BadWeight { goal: g, .. } => {
            (Some("goal"), goal(g))
        }
        GoapDefError::DuplicateName { kind, name } => {
            let section = match *kind {
                "fact" => "fact",
                "action" => "action",
                _ => "goal",
            };
            (Some(section), second(kind, name))
        }
        GoapDefError::EmptyName { kind } => match *kind {
            "fact" => (Some("fact"), doc.facts.iter().position(|f| f.name.is_empty())),
            "action" => (Some("action"), doc.actions.iter().position(|a| a.name.is_empty())),
            "leaf" => (
                Some("action"),
                doc.actions
                    .iter()
                    .position(|a| a.leaf.as_ref().is_some_and(String::is_empty)),
            ),
            _ => (Some("goal"), doc.goals.iter().position(|g| g.name.is_empty())),
        },
        _ => (None, None),
    }
}

/// Parses `text`. A file that parses but breaks a rule opens (its issue is shown); text that is not
/// the format, or a version this build does not read, does not.
///
/// # Errors
///
/// The runtime's parse or version error as `(code, message)`.
pub fn parse(text: &str) -> Result<GoapDef, (String, String)> {
    GoapDef::parse_unchecked(text).map_err(|e| (e.code().to_string(), e.to_string()))
}

/// The canonical text the editor saves (the runtime's own writer).
///
/// # Errors
///
/// The document is invalid (`(code, message)` of its issue), or the writer failed.
pub fn to_canonical(doc: &GoapDef) -> Result<String, (String, String)> {
    if let Some(issue) = issue(doc) {
        return Err((issue.code, issue.message));
    }
    doc.to_ron().map_err(|e| (e.code().to_string(), e.to_string()))
}

/// A value in an op: a boolean for a boolean fact, a whole number for an integer fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpValue {
    /// For a boolean fact.
    Bool(bool),
    /// For an integer fact.
    Int(i64),
}

/// One edit operation (`editor.goap_edit { ops }`, the panel's edits). Actions and goals are addressed
/// by index (`editor.goap_state` lists them), facts by name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoapOp {
    /// Sets the file's name.
    SetName {
        /// The name.
        text: String,
    },
    /// Declares a fact at the end of the table.
    AddFact {
        /// Its name (the blackboard key).
        name: String,
        /// `bool` or `int`.
        kind: String,
    },
    /// Removes a fact. A condition or effect still using it makes the file invalid.
    RemoveFact {
        /// The fact.
        name: String,
    },
    /// Renames a fact and every condition, effect and weight using it.
    RenameFact {
        /// The fact.
        name: String,
        /// The new name.
        to: String,
    },
    /// Changes a fact's kind (conditions and effects of the other kind then make the file invalid).
    SetFactKind {
        /// The fact.
        name: String,
        /// `bool` or `int`.
        kind: String,
    },
    /// Adds an action at `index` (default: the end) with no conditions or effects. `name` defaults to
    /// the first free `action_<n>`, `cost` to 1.
    AddAction {
        /// Its name.
        #[serde(default)]
        name: Option<String>,
        /// Its cost.
        #[serde(default)]
        cost: Option<f32>,
        /// Where it goes.
        #[serde(default)]
        index: Option<usize>,
    },
    /// Removes an action.
    RemoveAction {
        /// The action.
        action: usize,
    },
    /// Moves an action (the planner's tie-break order).
    MoveAction {
        /// The action.
        action: usize,
        /// Its new position.
        to: usize,
    },
    /// Sets action fields. `leaf` "" clears the leaf.
    SetAction {
        /// The action.
        action: usize,
        /// New name.
        #[serde(default)]
        name: Option<String>,
        /// New cost.
        #[serde(default)]
        cost: Option<f32>,
        /// New leaf ("" clears it).
        #[serde(default)]
        leaf: Option<String>,
    },
    /// Adds a precondition: `{ fact, value: true }` for a boolean fact, `{ fact, cmp, value: 2 }` for
    /// an integer fact (`cmp` eq, ne, lt, le, gt or ge; default eq).
    AddPrecondition {
        /// The action.
        action: usize,
        /// The fact.
        fact: String,
        /// The comparison (integer facts).
        #[serde(default)]
        cmp: Option<String>,
        /// The value.
        value: OpValue,
    },
    /// Removes precondition `index` of an action.
    RemovePrecondition {
        /// The action.
        action: usize,
        /// The precondition.
        index: usize,
    },
    /// Adds an effect: `{ fact, value: true }` for a boolean fact, `{ fact, value: 3 }` (assign) or
    /// `{ fact, value: 1, add: true }` (add) for an integer fact.
    AddEffect {
        /// The action.
        action: usize,
        /// The fact.
        fact: String,
        /// The value.
        value: OpValue,
        /// Add instead of assign (integer facts).
        #[serde(default)]
        add: bool,
    },
    /// Removes effect `index` of an action.
    RemoveEffect {
        /// The action.
        action: usize,
        /// The effect.
        index: usize,
    },
    /// Adds a goal at the end with no conditions. `name` defaults to the first free `goal_<n>`.
    AddGoal {
        /// Its name.
        #[serde(default)]
        name: Option<String>,
        /// Its priority (default 0).
        #[serde(default)]
        priority: Option<f32>,
    },
    /// Removes a goal.
    RemoveGoal {
        /// The goal.
        goal: usize,
    },
    /// Sets goal fields.
    SetGoal {
        /// The goal.
        goal: usize,
        /// New name.
        #[serde(default)]
        name: Option<String>,
        /// New priority.
        #[serde(default)]
        priority: Option<f32>,
    },
    /// Adds a goal condition (the shape of `add_precondition`).
    AddCondition {
        /// The goal.
        goal: usize,
        /// The fact.
        fact: String,
        /// The comparison (integer facts).
        #[serde(default)]
        cmp: Option<String>,
        /// The value.
        value: OpValue,
    },
    /// Removes condition `index` of a goal (and its weight when no other condition uses the fact).
    RemoveCondition {
        /// The goal.
        goal: usize,
        /// The condition.
        index: usize,
    },
    /// Sets (or with `weight` absent, clears) the heuristic weight of a goal fact.
    SetWeight {
        /// The goal.
        goal: usize,
        /// The fact.
        fact: String,
        /// The weight.
        #[serde(default)]
        weight: Option<f32>,
    },
}

/// Why an edit batch was refused. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoapEditError {
    /// `not_open`, `bad_op` (the op does not fit the document), `unknown_fact` (an op names a fact the
    /// table does not declare) or `invalid_asset` (the batch would make a valid document invalid).
    pub reason: &'static str,
    /// The op at fault (`None` for `invalid_asset`: the batch as a whole).
    pub op_index: Option<usize>,
    /// The runtime's error code, for `invalid_asset`.
    pub code: Option<String>,
    /// What went wrong.
    pub message: String,
}

fn bad_op(i: usize, message: impl Into<String>) -> GoapEditError {
    GoapEditError {
        reason: "bad_op",
        op_index: Some(i),
        code: None,
        message: message.into(),
    }
}

fn index_of<T>(list: &[T], index: usize, what: &str, i: usize) -> Result<usize, GoapEditError> {
    if index < list.len() {
        Ok(index)
    } else {
        Err(bad_op(
            i,
            format!("{what} {index} does not exist ({} declared)", list.len()),
        ))
    }
}

fn parse_kind(kind: &str, i: usize) -> Result<GoapFactKind, GoapEditError> {
    match kind {
        "bool" => Ok(GoapFactKind::Bool),
        "int" => Ok(GoapFactKind::Int),
        other => Err(bad_op(i, format!("unknown kind `{other}`: bool or int"))),
    }
}

fn fact_kind(doc: &GoapDef, fact: &str, i: usize) -> Result<GoapFactKind, GoapEditError> {
    doc.facts
        .iter()
        .find(|f| f.name == fact)
        .map(|f| f.kind)
        .ok_or_else(|| GoapEditError {
            reason: "unknown_fact",
            op_index: Some(i),
            code: None,
            message: format!("the fact table does not declare `{fact}`"),
        })
}

fn int_value(value: OpValue, i: usize) -> Result<i32, GoapEditError> {
    match value {
        OpValue::Int(v) => {
            i32::try_from(v).map_err(|_| bad_op(i, format!("{v} does not fit an integer fact (i32)")))
        }
        OpValue::Bool(_) => Err(bad_op(i, "an integer fact takes a whole number")),
    }
}

/// A condition on `fact` as the op describes it, checked against the fact's kind.
fn condition(
    doc: &GoapDef,
    fact: &str,
    cmp: Option<&str>,
    value: OpValue,
    i: usize,
) -> Result<GoapCondDef, GoapEditError> {
    match fact_kind(doc, fact, i)? {
        GoapFactKind::Bool => {
            if cmp.is_some() {
                return Err(bad_op(i, "a boolean fact takes no `cmp`"));
            }
            match value {
                OpValue::Bool(v) => Ok(GoapCondDef::Is(fact.to_string(), v)),
                OpValue::Int(_) => Err(bad_op(i, "a boolean fact takes true or false")),
            }
        }
        GoapFactKind::Int => {
            let cmp = match cmp {
                None => GoapCmp::Eq,
                Some(name) => GoapCmp::parse(name)
                    .ok_or_else(|| bad_op(i, format!("unknown cmp `{name}`: eq, ne, lt, le, gt or ge")))?,
            };
            Ok(GoapCondDef::Int(fact.to_string(), cmp, int_value(value, i)?))
        }
    }
}

fn free_name(prefix: &str, taken: impl Fn(&str) -> bool) -> String {
    (0..)
        .map(|n| format!("{prefix}_{n}"))
        .find(|name| !taken(name))
        .unwrap_or_else(|| prefix.to_string())
}

fn rename_in_conditions(list: &mut [GoapCondDef], from: &str, to: &str) {
    for cond in list {
        match cond {
            GoapCondDef::Is(fact, _) | GoapCondDef::Int(fact, _, _) if fact == from => to.clone_into(fact),
            _ => {}
        }
    }
}

fn apply_op(doc: &mut GoapDef, op: &GoapOp, i: usize) -> Result<(), GoapEditError> {
    match op {
        GoapOp::SetName { text } => doc.name.clone_from(text),
        GoapOp::AddFact { name, kind } => {
            let kind = parse_kind(kind, i)?;
            doc.facts.push(GoapFactDef {
                name: name.clone(),
                kind,
            });
        }
        GoapOp::RemoveFact { name } => {
            fact_kind(doc, name, i)?;
            doc.facts.retain(|f| &f.name != name);
        }
        GoapOp::RenameFact { name, to } => {
            fact_kind(doc, name, i)?;
            for fact in &mut doc.facts {
                if &fact.name == name {
                    fact.name.clone_from(to);
                }
            }
            for action in &mut doc.actions {
                rename_in_conditions(&mut action.requires, name, to);
                for effect in &mut action.effects {
                    match effect {
                        GoapEffectDef::Set(fact, _)
                        | GoapEffectDef::SetInt(fact, _)
                        | GoapEffectDef::Add(fact, _)
                            if fact == name =>
                        {
                            fact.clone_from(to);
                        }
                        _ => {}
                    }
                }
            }
            for goal in &mut doc.goals {
                rename_in_conditions(&mut goal.conditions, name, to);
                if let Some(weight) = goal.weights.remove(name) {
                    goal.weights.insert(to.clone(), weight);
                }
            }
        }
        GoapOp::SetFactKind { name, kind } => {
            fact_kind(doc, name, i)?;
            let kind = parse_kind(kind, i)?;
            for fact in &mut doc.facts {
                if &fact.name == name {
                    fact.kind = kind;
                }
            }
        }
        GoapOp::AddAction { name, cost, index } => {
            let name = name
                .clone()
                .unwrap_or_else(|| free_name("action", |n| doc.actions.iter().any(|a| a.name == n)));
            let at = index.unwrap_or(doc.actions.len());
            if at > doc.actions.len() {
                return Err(bad_op(
                    i,
                    format!("index {at} is past the end ({})", doc.actions.len()),
                ));
            }
            doc.actions.insert(
                at,
                GoapActionDef {
                    name,
                    cost: cost.unwrap_or(1.0),
                    requires: Vec::new(),
                    effects: Vec::new(),
                    leaf: None,
                },
            );
        }
        GoapOp::RemoveAction { action } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            doc.actions.remove(a);
        }
        GoapOp::MoveAction { action, to } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            let to = index_of(&doc.actions, *to, "position", i)?;
            let moved = doc.actions.remove(a);
            doc.actions.insert(to, moved);
        }
        GoapOp::SetAction {
            action,
            name,
            cost,
            leaf,
        } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            let action = &mut doc.actions[a];
            if let Some(name) = name {
                action.name.clone_from(name);
            }
            if let Some(cost) = cost {
                action.cost = *cost;
            }
            if let Some(leaf) = leaf {
                action.leaf = (!leaf.is_empty()).then(|| leaf.clone());
            }
        }
        GoapOp::AddPrecondition {
            action,
            fact,
            cmp,
            value,
        } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            let cond = condition(doc, fact, cmp.as_deref(), *value, i)?;
            doc.actions[a].requires.push(cond);
        }
        GoapOp::RemovePrecondition { action, index } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            let c = index_of(&doc.actions[a].requires, *index, "precondition", i)?;
            doc.actions[a].requires.remove(c);
        }
        GoapOp::AddEffect {
            action,
            fact,
            value,
            add,
        } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            let effect = match fact_kind(doc, fact, i)? {
                GoapFactKind::Bool => match (value, add) {
                    (OpValue::Bool(v), false) => GoapEffectDef::Set(fact.clone(), *v),
                    (_, true) => return Err(bad_op(i, "`add` is for integer facts")),
                    (OpValue::Int(_), false) => return Err(bad_op(i, "a boolean fact takes true or false")),
                },
                GoapFactKind::Int => {
                    let v = int_value(*value, i)?;
                    if *add {
                        GoapEffectDef::Add(fact.clone(), v)
                    } else {
                        GoapEffectDef::SetInt(fact.clone(), v)
                    }
                }
            };
            doc.actions[a].effects.push(effect);
        }
        GoapOp::RemoveEffect { action, index } => {
            let a = index_of(&doc.actions, *action, "action", i)?;
            let e = index_of(&doc.actions[a].effects, *index, "effect", i)?;
            doc.actions[a].effects.remove(e);
        }
        GoapOp::AddGoal { name, priority } => {
            let name = name
                .clone()
                .unwrap_or_else(|| free_name("goal", |n| doc.goals.iter().any(|g| g.name == n)));
            doc.goals.push(GoapGoalDef {
                name,
                priority: priority.unwrap_or(0.0),
                conditions: Vec::new(),
                weights: Default::default(),
            });
        }
        GoapOp::RemoveGoal { goal } => {
            let g = index_of(&doc.goals, *goal, "goal", i)?;
            doc.goals.remove(g);
        }
        GoapOp::SetGoal { goal, name, priority } => {
            let g = index_of(&doc.goals, *goal, "goal", i)?;
            if let Some(name) = name {
                doc.goals[g].name.clone_from(name);
            }
            if let Some(priority) = priority {
                doc.goals[g].priority = *priority;
            }
        }
        GoapOp::AddCondition {
            goal,
            fact,
            cmp,
            value,
        } => {
            let g = index_of(&doc.goals, *goal, "goal", i)?;
            let cond = condition(doc, fact, cmp.as_deref(), *value, i)?;
            doc.goals[g].conditions.push(cond);
        }
        GoapOp::RemoveCondition { goal, index } => {
            let g = index_of(&doc.goals, *goal, "goal", i)?;
            let c = index_of(&doc.goals[g].conditions, *index, "condition", i)?;
            let removed = doc.goals[g].conditions.remove(c);
            let fact = removed.fact();
            if !doc.goals[g].conditions.iter().any(|c| c.fact() == fact) {
                doc.goals[g].weights.remove(fact);
            }
        }
        GoapOp::SetWeight { goal, fact, weight } => {
            let g = index_of(&doc.goals, *goal, "goal", i)?;
            fact_kind(doc, fact, i)?;
            match weight {
                Some(w) => {
                    doc.goals[g].weights.insert(fact.clone(), *w);
                }
                None => {
                    doc.goals[g].weights.remove(fact);
                }
            }
        }
    }
    Ok(())
}

/// Applies `ops` in order to a copy of `doc` (all or nothing), then checks the result: a batch that
/// makes a valid document invalid is refused with `invalid_asset`.
///
/// # Errors
///
/// The first op that does not fit (`bad_op`, `unknown_fact`), or the runtime's error for the result
/// (`invalid_asset`).
pub fn apply_ops(doc: &GoapDef, ops: &[GoapOp]) -> Result<GoapDef, GoapEditError> {
    let mut after = doc.clone();
    for (i, op) in ops.iter().enumerate() {
        apply_op(&mut after, op, i)?;
    }
    if doc.validate().is_ok()
        && let Some(issue) = issue(&after)
    {
        return Err(GoapEditError {
            reason: "invalid_asset",
            op_index: None,
            code: Some(issue.code),
            message: issue.message,
        });
    }
    Ok(after)
}

/// One step of a preview plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewStep {
    /// The action.
    pub name: String,
    /// What the planner charged for it.
    pub cost: f32,
    /// The leaf the file names for it.
    pub leaf: Option<String>,
}

/// The runtime planner's answer for a typed start state.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GoapPreview {
    /// The goal planned for (`None`: no goal to plan for).
    pub goal: Option<String>,
    /// Whether the start state already satisfies it.
    pub satisfied: bool,
    /// The steps, in order (empty on failure or when satisfied).
    pub steps: Vec<PreviewStep>,
    /// The plan's total cost.
    pub total_cost: f32,
    /// Nodes the search expanded.
    pub nodes_expanded: usize,
    /// `no_plan`, `limit_reached` or `invalid_action` when the search failed.
    pub error: Option<String>,
}

/// Why a preview could not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewError {
    /// `invalid_asset`, `unknown_fact` or `bad_op` (an unknown goal name).
    pub reason: &'static str,
    /// The runtime's code, for `invalid_asset`.
    pub code: Option<String>,
    /// What went wrong.
    pub message: String,
}

/// Plans from `start` (fact name → value; a boolean fact reads non-zero as true; facts left out are
/// false / 0) toward `goal` (a goal name; `None` picks the highest-priority goal `start` does not
/// satisfy, as a running agent does) with the runtime planner, without its cache, at most `max_nodes`
/// expansions.
///
/// # Errors
///
/// The document does not compile (`invalid_asset`), a start fact is not declared (`unknown_fact`), or
/// the goal name is unknown (`bad_op`).
pub fn preview(
    doc: &GoapDef,
    start: &[(String, i64)],
    goal: Option<&str>,
    max_nodes: usize,
) -> Result<GoapPreview, PreviewError> {
    let _span = tracing::debug_span!(target: "regia_editor", "goap_editor_preview").entered();
    let asset = doc.compile_asset().map_err(|e| PreviewError {
        reason: "invalid_asset",
        code: Some(e.code().to_string()),
        message: e.to_string(),
    })?;
    let state = asset.state_from(start).map_err(|e| PreviewError {
        reason: "unknown_fact",
        code: None,
        message: e.to_string(),
    })?;
    let index = match goal {
        Some(name) => {
            Some(
                asset
                    .goals()
                    .iter()
                    .position(|g| g.name == name)
                    .ok_or_else(|| PreviewError {
                        reason: "bad_op",
                        code: None,
                        message: format!("no goal `{name}`"),
                    })?,
            )
        }
        None => asset.pick_goal(&state),
    };
    let Some(index) = index else {
        return Ok(GoapPreview {
            goal: None,
            satisfied: true,
            steps: Vec::new(),
            total_cost: 0.0,
            nodes_expanded: 0,
            error: None,
        });
    };
    let target = &asset.goals()[index];
    let options = PlanOptions {
        max_nodes,
        use_cache: false,
        ..PlanOptions::default()
    };
    let mut out = GoapPreview {
        goal: Some(target.name.clone()),
        satisfied: target.goal.is_satisfied_by(&state),
        steps: Vec::new(),
        total_cost: 0.0,
        nodes_expanded: 0,
        error: None,
    };
    match asset.planner().plan(&state, &target.goal, &options) {
        Ok(plan) => {
            out.steps = plan
                .steps()
                .iter()
                .map(|s| PreviewStep {
                    name: s.name.clone(),
                    cost: s.cost,
                    leaf: asset.leaf(s.action_index).map(str::to_string),
                })
                .collect();
            out.total_cost = plan.total_cost();
            out.nodes_expanded = plan.nodes_expanded();
        }
        Err(error) => {
            out.error = Some(
                match error {
                    PlanError::NoPlan => "no_plan",
                    PlanError::LimitReached => "limit_reached",
                    PlanError::InvalidAction => "invalid_action",
                }
                .to_string(),
            );
        }
    }
    Ok(out)
}

/// The GOAP editor's world resource: the open document and its undo session.
#[derive(Resource, Default)]
pub struct GoapEditor {
    /// The file the document saves to (`None` for a new document not saved yet).
    pub path: Option<PathBuf>,
    /// The open document (`None`: nothing open).
    pub doc: Option<GoapDef>,
    /// The document as last opened or saved (`None`: never saved).
    saved: Option<GoapDef>,
    /// Bumped by every document change.
    pub revision: u64,
    /// Which document is open: undo entries of another document do nothing.
    session: u64,
    /// Last action's status line.
    pub toast: String,
    /// The selected action.
    pub selected_action: Option<usize>,
    /// The selected goal.
    pub selected_goal: Option<usize>,
    /// A saved document waiting to reach the play world's `GoapDefs` ([`pump`]).
    push_pending: bool,
    /// The agent paths the last push updated.
    pub pushed: Vec<String>,
    /// Running agents in the play world, refreshed by [`pump`] even when nothing was just saved.
    /// Empty when the game is not playing.
    pub live: Vec<GoapLiveAgent>,
    /// Panel state (text fields, preview start state).
    pub ui: panel::PanelState,
}

/// One running GOAP agent, as the panel and `editor.goap_state` show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoapLiveAgent {
    /// The agent's entity bits in the play world.
    pub entity: u64,
    /// The `.goap.ron` path the agent loaded (empty when it was built in code).
    pub path: String,
    /// The current action name, empty when the agent has no current step.
    pub action: String,
    /// Plan step names, in order.
    pub steps: Vec<String>,
    /// Whether a search is in progress.
    pub planning: bool,
}

impl GoapEditor {
    /// The open document's identity in the undo history ([`crate::command::HistoryScope`]).
    pub(crate) fn history_session(&self) -> u64 {
        self.session
    }

    /// Whether a document is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.doc.is_some()
    }

    /// Whether the document differs from the file.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.doc.is_some() && self.saved != self.doc
    }

    /// Whether opening another document would lose work.
    #[must_use]
    pub fn has_unsaved_work(&self) -> bool {
        let untouched_starter =
            self.saved.is_none() && self.doc.as_ref().is_some_and(|doc| *doc == starter());
        self.dirty() && !untouched_starter
    }

    fn select_first(&mut self) {
        let doc = self.doc.as_ref();
        self.selected_action = doc.is_some_and(|d| !d.actions.is_empty()).then_some(0);
        self.selected_goal = doc.is_some_and(|d| !d.goals.is_empty()).then_some(0);
    }

    /// Starts a new document (the starter content), saved to `path` later.
    pub fn new_document(&mut self, path: Option<PathBuf>) {
        self.doc = Some(starter());
        self.path = path;
        self.saved = None;
        self.session += 1;
        self.revision += 1;
        self.select_first();
        self.toast = "new .goap.ron document".into();
    }

    /// Opens a `.goap.ron`.
    ///
    /// # Errors
    ///
    /// Not a `.goap.ron`, unreadable, or text the runtime cannot parse: `(code, message)`.
    pub fn open(&mut self, path: &Path) -> Result<(), (String, String)> {
        if !is_goap_path(&path.to_string_lossy()) {
            return Err((
                "bad_path".to_string(),
                format!("{} is not a .goap.ron file", path.display()),
            ));
        }
        let text = regia_agent::confined_fs::read_to_string(path).map_err(|e| {
            (
                "open_failed".to_string(),
                format!("cannot read {}: {e}", path.display()),
            )
        })?;
        let doc = parse(&text)?;
        self.saved = Some(doc.clone());
        self.doc = Some(doc);
        self.path = Some(path.to_path_buf());
        self.session += 1;
        self.revision += 1;
        self.select_first();
        self.toast = format!("opened {}", path.display());
        Ok(())
    }

    /// Saves the canonical text to `path` (or the open path), atomically, through the editor's atomic
    /// writer. Returns the path.
    ///
    /// # Errors
    ///
    /// `(reason, message)`: `not_open`, `invalid_asset` (the runtime would refuse the file; the message
    /// starts with its code), `save_failed` (no path, not a `.goap.ron`, or a failed write).
    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf, (&'static str, String)> {
        let Some(doc) = self.doc.as_ref() else {
            return Err(("not_open", "no GOAP document is open".into()));
        };
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .ok_or_else(|| ("save_failed", "no path: pass one to save as".to_string()))?;
        if !is_goap_path(&path.to_string_lossy()) {
            return Err((
                "save_failed",
                format!("{} is not a .goap.ron path", path.display()),
            ));
        }
        let text =
            to_canonical(doc).map_err(|(code, message)| ("invalid_asset", format!("{code}: {message}")))?;
        crate::atomic_write::write_atomic(&path, text.as_bytes()).map_err(|e| ("save_failed", e))?;
        self.saved = Some(doc.clone());
        self.path = Some(path.clone());
        self.push_pending = true;
        self.toast = format!("saved {}", path.display());
        Ok(path)
    }
}

/// Resolves a user path: absolute as given, otherwise under the project root.
#[must_use]
pub fn resolve_path(world: &World, path: &str) -> PathBuf {
    crate::bt_editor::resolve_path(world, path)
}

/// A snapshot edit of the document on the shared undo stack. It belongs to the document it was made
/// in: once another document is open it does nothing.
pub struct GoapEdit {
    label: String,
    merge_key: Option<String>,
    session: u64,
    before: GoapDef,
    after: GoapDef,
}

impl GoapEdit {
    fn set(world: &mut World, session: u64, doc: &GoapDef) {
        let mut editor = world.get_resource_or_insert_with(GoapEditor::default);
        if editor.session != session {
            editor.toast = "that undo step belongs to a document that is no longer open".into();
            return;
        }
        let (actions, goals) = (doc.actions.len(), doc.goals.len());
        editor.doc = Some(doc.clone());
        editor.revision += 1;
        if editor.selected_action.is_some_and(|s| s >= actions) {
            editor.selected_action = actions.checked_sub(1);
        }
        if editor.selected_goal.is_some_and(|s| s >= goals) {
            editor.selected_goal = goals.checked_sub(1);
        }
    }
}

impl EditorCommand for GoapEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::GOAP,
            self.session,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<GoapEdit>() else {
            return false;
        };
        if self.merge_key.is_some() && self.merge_key == next.merge_key && self.session == next.session {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        format!("GOAP: {}", self.label)
    }
}

/// Applies `ops` to the open document as one undo step (merged with the previous step when both carry
/// the same `merge_key`, e.g. dragging one value). When nothing changed, the document and the stack
/// stay.
///
/// # Errors
///
/// `not_open` when no document is open, or the errors of [`apply_ops`].
pub fn edit(
    world: &mut World,
    label: &str,
    merge_key: Option<String>,
    ops: &[GoapOp],
) -> Result<(), GoapEditError> {
    let (before, session) = {
        let editor = world.get_resource_or_insert_with(GoapEditor::default);
        match editor.doc.clone() {
            Some(doc) => (doc, editor.session),
            None => {
                return Err(GoapEditError {
                    reason: "not_open",
                    op_index: None,
                    code: None,
                    message: "no GOAP document is open".into(),
                });
            }
        }
    };
    let after = apply_ops(&before, ops)?;
    if after == before {
        return Ok(());
    }
    let mut command = GoapEdit {
        label: label.to_string(),
        merge_key,
        session,
        before,
        after,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    Ok(())
}

/// Running `GoapAgent`s, sorted by entity bits so the panel order does not follow spawn order.
fn snapshot_live(play: &mut World) -> Vec<GoapLiveAgent> {
    let mut query = play.query::<(Entity, &regia_ai::GoapAgent)>();
    let mut rows: Vec<GoapLiveAgent> = query
        .iter(play)
        .map(|(entity, agent)| GoapLiveAgent {
            entity: entity.to_bits(),
            path: agent.path.clone(),
            action: agent.current_action().unwrap_or("").to_string(),
            steps: agent
                .plan()
                .map(|plan| plan.steps().iter().map(|step| step.name.clone()).collect())
                .unwrap_or_default(),
            planning: agent.is_planning(),
        })
        .collect();
    rows.sort_by_key(|row| row.entity);
    rows
}

/// Whether `agent_path` (under `assets/`) names the file `open` (the open document's path).
fn names_file(open: Option<&Path>, agent_path: &str) -> bool {
    !agent_path.is_empty() && open.is_some_and(|open| open.ends_with(Path::new(agent_path)))
}

/// Editor-loop hook, once per frame: while the game plays, hands a just-saved `.goap.ron` to the play
/// world's `GoapDefs` for every agent whose `path` names that file, so the agents rebind on the next frame
/// and replan on the next fixed step (the hot-reload rule) without waiting for a file watcher. Does nothing
/// until the editor resource exists (the panel was opened).
pub fn pump(edit: &mut World, session: Option<&mut PieSession>) {
    pump_world(edit, session.map(|s| s.app.world_mut()));
}

/// [`pump`] against any play world (the headless tests drive one directly).
pub fn pump_world(edit: &mut World, play: Option<&mut World>) {
    if !edit.contains_resource::<GoapEditor>() {
        return;
    }
    let Some(play) = play else {
        edit.resource_mut::<GoapEditor>().live.clear();
        return;
    };
    let live = snapshot_live(play);
    let mut editor = edit.resource_mut::<GoapEditor>();
    editor.live = live;
    if !std::mem::take(&mut editor.push_pending) {
        return;
    }
    let Some(doc) = editor.doc.clone() else {
        return;
    };
    if !play.contains_resource::<regia_ai::goap_asset::GoapDefs>() {
        return;
    }
    let _span = tracing::debug_span!(target: "regia_editor", "goap_editor_pump").entered();
    let mut paths: Vec<String> = {
        let mut query = play.query::<&regia_ai::GoapAgent>();
        query
            .iter(play)
            .filter(|agent| names_file(editor.path.as_deref(), &agent.path))
            .map(|agent| agent.path.clone())
            .collect()
    };
    paths.sort();
    paths.dedup();
    let mut defs = play.resource_mut::<regia_ai::goap_asset::GoapDefs>();
    editor.pushed = paths
        .into_iter()
        .filter(|path| defs.insert(path.clone(), doc.clone()).is_ok())
        .collect();
    if !editor.pushed.is_empty() {
        editor.toast = format!(
            "saved; running agents replan from the next step ({})",
            editor.pushed.join(", ")
        );
    }
}
