// SPDX-License-Identifier: MPL-2.0
//! Detached compiler metadata for tooling that generates logic programs.
//!
//! These values copy already-resolved forms; they never expose task instances, mutable graph
//! state, or a second name-resolution implementation. Enable the `logic-eject` feature to use them.

use super::{CAction, CBinding, CCond, LogicGraph, LogicScope, LogicSetOp};
use crate::blackboard::BbValue;
use crate::logic::LogicGraphDef;
use crate::state_tree::Condition;

/// A validated condition with each key's scope resolved.
#[derive(Clone)]
pub enum CompiledCondition {
    /// A leaf condition whose key no longer includes its scope prefix.
    Leaf(LogicScope, Condition),
    /// Boolean negation.
    Not(Box<Self>),
    /// Short-circuit conjunction, in declaration order.
    All(Vec<Self>),
    /// Short-circuit disjunction, in declaration order.
    Any(Vec<Self>),
}

impl From<&CCond> for CompiledCondition {
    fn from(value: &CCond) -> Self {
        match value {
            CCond::Leaf(scope, condition) => Self::Leaf(*scope, condition.clone()),
            CCond::Not(inner) => Self::Not(Box::new(Self::from(inner.as_ref()))),
            CCond::All(items) => Self::All(items.iter().map(Self::from).collect()),
            CCond::Any(items) => Self::Any(items.iter().map(Self::from).collect()),
        }
    }
}

/// A compiled literal or a scoped blackboard read.
#[derive(Clone)]
pub enum CompiledBinding {
    /// The validated value, preserving its numeric type and bits.
    Literal(BbValue),
    /// Scope, bare key, and the resolved label used in runtime diagnostics.
    Ref(LogicScope, String, String),
}

impl From<&CBinding> for CompiledBinding {
    fn from(value: &CBinding) -> Self {
        match value {
            CBinding::Literal(value) => Self::Literal(value.clone()),
            CBinding::Ref(scope, key, label) => Self::Ref(*scope, key.clone(), label.clone()),
        }
    }
}

/// A compiled action without its task instance or parameter scratch storage.
#[derive(Clone)]
pub enum CompiledAction {
    /// Write, increment, or append a blackboard value.
    Set {
        /// The binding naming the destination key.
        key: CompiledBinding,
        /// The resolved destination when the key is literal.
        fixed: Option<(LogicScope, String)>,
        /// The operation.
        op: LogicSetOp,
        /// The optional value; increment defaults to one.
        value: Option<CompiledBinding>,
    },
    /// Queue a named event for the next tick.
    Emit {
        /// Literal event name or blackboard reference.
        event: CompiledBinding,
        /// Target entity; absent means the graph entity.
        target: Option<CompiledBinding>,
    },
    /// Enable or disable an entity.
    Toggle {
        /// Whether the entity becomes enabled.
        enable: bool,
        /// Target entity; absent means the graph entity.
        target: Option<CompiledBinding>,
    },
    /// Invoke a registered task with bindings in compiled order.
    Task {
        /// Parameter names and their bindings.
        set: Vec<(String, CompiledBinding)>,
    },
}

/// One action's registered path and resolved behavior.
#[derive(Clone)]
pub struct CompiledActionSlot {
    /// Registered task path, also used in runtime traces.
    pub path: String,
    /// Resolved behavior.
    pub action: CompiledAction,
}

/// One rule's resolved body in declaration order.
#[derive(Clone)]
pub struct CompiledRule {
    /// The original unique rule name.
    pub name: String,
    /// Resolved condition.
    pub cond: CompiledCondition,
    /// Resolved actions in execution order.
    pub actions: Vec<CompiledActionSlot>,
}

/// A detached view of an interpreted graph for source generation. Modifying it never changes the
/// graph, and no runtime task instance is cloned or reconstructed to create it.
#[derive(Clone)]
pub struct CompiledLogicGraph {
    /// Validated declarations, event arms, and authoring text.
    pub def: LogicGraphDef,
    /// Resolved rule bodies, in declaration order.
    pub rules: Vec<CompiledRule>,
    /// Whether firings need to retain an event payload.
    pub uses_event: bool,
}

impl LogicGraph {
    /// Copies the compiled metadata for a tooling consumer. Returns `None` for an ejected program,
    /// whose Rust bodies cannot be converted back into a graph.
    #[must_use]
    pub fn compiled_view(&self) -> Option<CompiledLogicGraph> {
        if self.program.is_some() {
            return None;
        }
        let rules = self
            .rules
            .iter()
            .map(|rule| {
                let actions = rule
                    .actions
                    .iter()
                    .map(|slot| {
                        let action = match &slot.action {
                            CAction::Set {
                                key,
                                fixed,
                                op,
                                value,
                            } => CompiledAction::Set {
                                key: key.into(),
                                fixed: fixed.clone(),
                                op: *op,
                                value: value.as_ref().map(CompiledBinding::from),
                            },
                            CAction::Emit { event, target } => CompiledAction::Emit {
                                event: event.into(),
                                target: target.as_ref().map(CompiledBinding::from),
                            },
                            CAction::Toggle { enable, target } => CompiledAction::Toggle {
                                enable: *enable,
                                target: target.as_ref().map(CompiledBinding::from),
                            },
                            CAction::Task { set, .. } => CompiledAction::Task {
                                set: set
                                    .iter()
                                    .map(|(name, value)| (name.clone(), value.into()))
                                    .collect(),
                            },
                            CAction::Ejected { .. } => return None,
                        };
                        Some(CompiledActionSlot {
                            path: slot.path.clone(),
                            action,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(CompiledRule {
                    name: rule.name.clone(),
                    cond: (&rule.cond).into(),
                    actions,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(CompiledLogicGraph {
            def: self.def.clone(),
            rules,
            uses_event: self.uses_event,
        })
    }
}
