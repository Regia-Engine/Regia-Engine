// SPDX-License-Identifier: MPL-2.0
//! GOAP as data (audit gap BA-1): the `.goap.ron` file (format `ai-goap`, version
//! [`GOAP_FORMAT_VERSION`]), its compiler into the runtime [`Planner`] and [`FactTable`], and the
//! hot-reloading [`GoapDefs`] slots a [`crate::GoapAgent`] built with
//! [`crate::GoapAgent::from_path`] reads.
//!
//! A file declares its facts by name (a fact table: booleans and small integers, at most
//! [`MAX_BOOL_FACTS`] and [`MAX_INT_FACTS`]), its actions (name, cost, preconditions, effects and an
//! optional leaf name the behavior-tree or state-tree side binds) and its goals (name, priority,
//! conditions and optional heuristic weights). [`GoapDef::compile`] checks every name and number and
//! builds exactly the planner a game would build in code: fact `i` of each kind is the `i`-th fact of
//! that kind in declaration order, actions keep their declaration order (the planner's tie-break),
//! so a file and the equivalent code plan the same steps.
//!
//! ```
//! use regia_ai::goap::{PlanOptions, WorldState};
//! use regia_ai::goap_asset::GoapDef;
//!
//! let def = GoapDef::from_ron(r#"(
//!     format_version: 1,
//!     facts: [(name: "has_axe", kind: Bool), (name: "has_wood", kind: Bool)],
//!     actions: [
//!         (name: "pick_up_axe", cost: 1.0, effects: [Set("has_axe", true)]),
//!         (name: "chop", cost: 2.0, requires: [Is("has_axe", true)], effects: [Set("has_wood", true)]),
//!     ],
//!     goals: [(name: "wood", conditions: [Is("has_wood", true)])],
//! )"#).expect("parses");
//! let asset = def.compile_asset().expect("valid");
//! let goal = &asset.goals()[0].goal;
//! let plan = asset.planner().plan(&WorldState::new(), goal, &PlanOptions::default()).expect("plan");
//! assert_eq!(plan.action_names().collect::<Vec<_>>(), ["pick_up_axe", "chop"]);
//! ```
//!
//! The runtime types in [`crate::goap`] are unchanged: serde lives on the definition types here only.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use regia_app::prelude::*;
use regia_asset::SourceAssetChanged;
use regia_ecs::ecs::message::{MessageCursor, Messages};
use regia_framework::table_source::{TableBytes, read_table};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::goap::{
    Action, FactTable, Goal, IntCmp, IntCondition, MAX_BOOL_FACTS, MAX_INT_FACTS, Planner, WorldState,
};

/// The format's registry name (`docs/formats/ai-goap.md`, `format-hashes.ron`).
pub const GOAP_FORMAT: &str = "ai-goap";

/// `.goap.ron` format version. Version 1 is the first published shape.
pub const GOAP_FORMAT_VERSION: u32 = 1;

/// The file suffix.
pub const GOAP_SUFFIX: &str = ".goap.ron";

/// The type path `.goap.ron` loads under ([`load_goap_definition`]).
pub const GOAP_TYPE_PATH: &str = "regia_ai::goap_asset::GoapDef";

/// The most actions one file may declare.
pub const MAX_GOAP_ACTIONS: usize = 256;

/// The most goals one file may declare.
pub const MAX_GOAP_GOALS: usize = 64;

/// The largest `.goap.ron` text [`GoapDef::from_ron`] reads.
pub const MAX_GOAP_TEXT_BYTES: usize = 1 << 20;

/// Why a `.goap.ron` was refused. [`GoapDefError::code`] is the stable lowercase code the editor and
/// the agent protocol report.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum GoapDefError {
    /// The text is not RON of this shape.
    #[error("parse: {0}")]
    Parse(String),
    /// The text is larger than [`MAX_GOAP_TEXT_BYTES`].
    #[error("text_too_large: {bytes} bytes (at most {max})")]
    TextTooLarge {
        /// The text's size.
        bytes: usize,
        /// The cap.
        max: usize,
    },
    /// `format_version` is newer than this build reads.
    #[error("newer_version: format_version {found} is newer than this build reads ({supported})")]
    NewerVersion {
        /// The version in the file.
        found: u32,
        /// The version this build reads.
        supported: u32,
    },
    /// `format_version` is not one this build reads (0).
    #[error("unsupported_version: format_version {found} (this build reads {supported})")]
    UnsupportedVersion {
        /// The version in the file.
        found: u32,
        /// The version this build reads.
        supported: u32,
    },
    /// A fact, action or goal name (or an action's leaf) is empty.
    #[error("empty_name: a {kind} name must not be empty")]
    EmptyName {
        /// `fact`, `action`, `goal` or `leaf`.
        kind: &'static str,
    },
    /// Two facts, actions or goals share a name.
    #[error("duplicate_name: two {kind}s are named `{name}`")]
    DuplicateName {
        /// `fact`, `action` or `goal`.
        kind: &'static str,
        /// The name.
        name: String,
    },
    /// More facts of one kind than the world state holds, or more actions or goals than the caps.
    #[error("too_many: {count} {kind} (at most {max})")]
    TooMany {
        /// `bool facts`, `int facts`, `actions` or `goals`.
        kind: &'static str,
        /// How many the file declares.
        count: usize,
        /// The cap.
        max: usize,
    },
    /// A condition or effect names a fact the table does not declare.
    #[error("unknown_fact: {owner} uses `{fact}`, which the fact table does not declare")]
    UnknownFact {
        /// `action <name>` or `goal <name>`.
        owner: String,
        /// The fact.
        fact: String,
    },
    /// A boolean condition or effect on an integer fact, or the other way round.
    #[error("fact_kind_mismatch: {owner} uses `{fact}` as a {used} fact, but it is declared {declared}")]
    FactKindMismatch {
        /// `action <name>` or `goal <name>`.
        owner: String,
        /// The fact.
        fact: String,
        /// How it is used (`bool` or `int`).
        used: &'static str,
        /// How it is declared.
        declared: &'static str,
    },
    /// One list asks two different things of one boolean fact.
    #[error("conflicting_condition: {owner} lists `{fact}` twice with different values")]
    Conflicting {
        /// `action <name>` (`requires` or `effects`) or `goal <name>`.
        owner: String,
        /// The fact.
        fact: String,
    },
    /// An action's cost is negative, NaN or infinite.
    #[error("bad_cost: action `{action}` has cost {cost} (finite and at least 0)")]
    BadCost {
        /// The action.
        action: String,
        /// The cost, as written.
        cost: String,
    },
    /// A goal's priority is NaN or infinite.
    #[error("bad_priority: goal `{goal}` has a priority that is not a finite number")]
    BadPriority {
        /// The goal.
        goal: String,
    },
    /// A goal weight is not a finite number above 0, or names a fact the goal has no condition on.
    #[error("bad_weight: goal `{goal}` weight on `{fact}`: {why}")]
    BadWeight {
        /// The goal.
        goal: String,
        /// The fact.
        fact: String,
        /// What is wrong.
        why: &'static str,
    },
    /// The file could not be written.
    #[error("write: {0}")]
    Write(String),
}

impl GoapDefError {
    /// The stable lowercase code (`data.code` on `invalid_asset`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "parse",
            Self::TextTooLarge { .. } => "text_too_large",
            Self::NewerVersion { .. } => "newer_version",
            Self::UnsupportedVersion { .. } => "unsupported_version",
            Self::EmptyName { .. } => "empty_name",
            Self::DuplicateName { .. } => "duplicate_name",
            Self::TooMany { .. } => "too_many",
            Self::UnknownFact { .. } => "unknown_fact",
            Self::FactKindMismatch { .. } => "fact_kind_mismatch",
            Self::Conflicting { .. } => "conflicting_condition",
            Self::BadCost { .. } => "bad_cost",
            Self::BadPriority { .. } => "bad_priority",
            Self::BadWeight { .. } => "bad_weight",
            Self::Write(_) => "write",
        }
    }

    /// Whether the text could not be read as a definition at all (not RON of this shape, too large or
    /// a version this build does not read), as opposed to a definition that breaks a rule.
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::Parse(_)
                | Self::TextTooLarge { .. }
                | Self::NewerVersion { .. }
                | Self::UnsupportedVersion { .. }
        )
    }
}

/// The kind of a declared fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GoapFactKind {
    /// A boolean fact (a `BbValue::Bool` blackboard key).
    Bool,
    /// A small integer fact (a numeric blackboard key, clamped to the `i32` range).
    Int,
}

impl GoapFactKind {
    /// `bool` or `int`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
        }
    }
}

/// One declared fact: the blackboard key it reads and its kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoapFactDef {
    /// The fact's name, which is also the blackboard key it is read from.
    pub name: String,
    /// Its kind.
    pub kind: GoapFactKind,
}

/// An integer comparison, as the file spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GoapCmp {
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

impl GoapCmp {
    /// Every comparison, in menu order.
    pub const ALL: [Self; 6] = [Self::Eq, Self::Ne, Self::Lt, Self::Le, Self::Gt, Self::Ge];

    /// The runtime comparison.
    #[must_use]
    pub const fn runtime(self) -> IntCmp {
        match self {
            Self::Eq => IntCmp::Eq,
            Self::Ne => IntCmp::Ne,
            Self::Lt => IntCmp::Lt,
            Self::Le => IntCmp::Le,
            Self::Gt => IntCmp::Gt,
            Self::Ge => IntCmp::Ge,
        }
    }

    /// The operator (`>=`).
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }

    /// The lowercase wire name (`ge`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
        }
    }

    /// The comparison named `name` (wire name or operator).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.name() == name || c.symbol() == name)
    }
}

/// One condition: a precondition of an action or a condition of a goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GoapCondDef {
    /// Boolean fact `.0` equals `.1`.
    Is(String, bool),
    /// Integer fact `.0` compared with `.2` by `.1`.
    Int(String, GoapCmp, i32),
}

impl GoapCondDef {
    /// The fact it reads.
    #[must_use]
    pub fn fact(&self) -> &str {
        match self {
            Self::Is(fact, _) | Self::Int(fact, _, _) => fact,
        }
    }

    /// A short label (`has_axe`, `!has_axe`, `wood >= 2`), as the editor's chips show it.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Is(fact, true) => fact.clone(),
            Self::Is(fact, false) => format!("!{fact}"),
            Self::Int(fact, cmp, value) => format!("{fact} {} {value}", cmp.symbol()),
        }
    }
}

/// One effect of an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GoapEffectDef {
    /// Boolean fact `.0` becomes `.1`.
    Set(String, bool),
    /// Integer fact `.0` becomes `.1`.
    SetInt(String, i32),
    /// Integer fact `.0` grows by `.1` (saturating).
    Add(String, i32),
}

impl GoapEffectDef {
    /// The fact it writes.
    #[must_use]
    pub fn fact(&self) -> &str {
        match self {
            Self::Set(fact, _) | Self::SetInt(fact, _) | Self::Add(fact, _) => fact,
        }
    }

    /// A short label (`has_axe`, `!has_axe`, `wood = 3`, `wood += 1`).
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Set(fact, true) => fact.clone(),
            Self::Set(fact, false) => format!("!{fact}"),
            Self::SetInt(fact, value) => format!("{fact} = {value}"),
            Self::Add(fact, delta) if *delta < 0 => format!("{fact} -= {}", delta.unsigned_abs()),
            Self::Add(fact, delta) => format!("{fact} += {delta}"),
        }
    }
}

/// One action in a `.goap.ron`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoapActionDef {
    /// Unique name: the identity a plan step carries.
    pub name: String,
    /// The static cost (finite, at least 0).
    pub cost: f32,
    /// Preconditions, all of which must hold.
    #[serde(default)]
    pub requires: Vec<GoapCondDef>,
    /// Effects: boolean ones are assignments; integer ones apply in order after them.
    #[serde(default)]
    pub effects: Vec<GoapEffectDef>,
    /// The behavior-tree or state-tree leaf that runs this action (a task path such as
    /// `game::ChopTree`); `None` when the game maps the action name itself.
    #[serde(default)]
    pub leaf: Option<String>,
}

/// One goal in a `.goap.ron`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoapGoalDef {
    /// Unique name.
    pub name: String,
    /// Higher wins when an agent picks its goal ([`GoapAsset::pick_goal`]). Finite.
    #[serde(default)]
    pub priority: f32,
    /// The partial state to reach.
    #[serde(default)]
    pub conditions: Vec<GoapCondDef>,
    /// Heuristic weights by fact (each a finite number above 0; a fact the goal has no condition
    /// on is refused). An unlisted fact weighs 1. Weights shape the search, never success.
    #[serde(default)]
    pub weights: BTreeMap<String, f32>,
}

/// A `.goap.ron` file (format `ai-goap`, version 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoapDef {
    /// [`GOAP_FORMAT_VERSION`].
    pub format_version: u32,
    /// A name for tools. May be empty.
    #[serde(default)]
    pub name: String,
    /// The fact table, in declaration order.
    #[serde(default)]
    pub facts: Vec<GoapFactDef>,
    /// The actions, in declaration order (the planner's tie-break between equal-cost plans).
    #[serde(default)]
    pub actions: Vec<GoapActionDef>,
    /// The goals.
    #[serde(default)]
    pub goals: Vec<GoapGoalDef>,
}

impl Default for GoapDef {
    fn default() -> Self {
        Self {
            format_version: GOAP_FORMAT_VERSION,
            name: String::new(),
            facts: Vec::new(),
            actions: Vec::new(),
            goals: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct VersionHeader {
    format_version: u32,
}

fn version_check(found: u32) -> Result<(), GoapDefError> {
    if found > GOAP_FORMAT_VERSION {
        Err(GoapDefError::NewerVersion {
            found,
            supported: GOAP_FORMAT_VERSION,
        })
    } else if found < GOAP_FORMAT_VERSION {
        Err(GoapDefError::UnsupportedVersion {
            found,
            supported: GOAP_FORMAT_VERSION,
        })
    } else {
        Ok(())
    }
}

fn read_header(text: &str) -> Result<VersionHeader, GoapDefError> {
    if text.len() > MAX_GOAP_TEXT_BYTES {
        return Err(GoapDefError::TextTooLarge {
            bytes: text.len(),
            max: MAX_GOAP_TEXT_BYTES,
        });
    }
    ron::from_str(text).map_err(|e| GoapDefError::Parse(e.to_string()))
}

/// Where a fact sits in the compiled world state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    kind: GoapFactKind,
    index: usize,
}

impl GoapDef {
    /// Parses `text` without checking the rules [`GoapDef::validate`] checks (the editor opens a
    /// file that breaks one so it can be repaired). The version is read first: a newer or older
    /// version is refused before the rest of the text is trusted.
    ///
    /// # Errors
    ///
    /// [`GoapDefError::Parse`], [`GoapDefError::TextTooLarge`], [`GoapDefError::NewerVersion`] or
    /// [`GoapDefError::UnsupportedVersion`].
    pub fn parse_unchecked(text: &str) -> Result<Self, GoapDefError> {
        version_check(read_header(text)?.format_version)?;
        ron::from_str(text).map_err(|e| GoapDefError::Parse(e.to_string()))
    }

    /// Parses and validates `text`.
    ///
    /// # Errors
    ///
    /// The errors of [`GoapDef::parse_unchecked`] and [`GoapDef::validate`].
    pub fn from_ron(text: &str) -> Result<Self, GoapDefError> {
        let def = Self::parse_unchecked(text)?;
        def.validate()?;
        Ok(def)
    }

    /// The canonical text (pretty RON). [`GoapDef::from_ron`] of it returns an equal definition, and
    /// writing that again gives the same text.
    ///
    /// # Errors
    ///
    /// [`GoapDefError::Write`] when the serializer fails.
    pub fn to_ron(&self) -> Result<String, GoapDefError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| GoapDefError::Write(e.to_string()))
    }

    /// Checks every rule [`GoapDef::compile`] relies on, in file order: the version, names (none
    /// empty, none repeated within facts, actions or goals), the caps, every condition and effect
    /// naming a declared fact of the right kind, no list asking two values of one boolean fact,
    /// costs, priorities and weights.
    ///
    /// # Errors
    ///
    /// The first rule broken.
    pub fn validate(&self) -> Result<(), GoapDefError> {
        self.fact_slots().map(|_| ())
    }

    /// The fact slots after the whole definition checks out.
    fn fact_slots(&self) -> Result<BTreeMap<&str, Slot>, GoapDefError> {
        version_check(self.format_version)?;
        let mut slots: BTreeMap<&str, Slot> = BTreeMap::new();
        let (mut bools, mut ints) = (0usize, 0usize);
        for fact in &self.facts {
            if fact.name.is_empty() {
                return Err(GoapDefError::EmptyName { kind: "fact" });
            }
            let counter = match fact.kind {
                GoapFactKind::Bool => &mut bools,
                GoapFactKind::Int => &mut ints,
            };
            let slot = Slot {
                kind: fact.kind,
                index: *counter,
            };
            *counter += 1;
            if slots.insert(fact.name.as_str(), slot).is_some() {
                return Err(GoapDefError::DuplicateName {
                    kind: "fact",
                    name: fact.name.clone(),
                });
            }
        }
        if bools > MAX_BOOL_FACTS {
            return Err(GoapDefError::TooMany {
                kind: "bool facts",
                count: bools,
                max: MAX_BOOL_FACTS,
            });
        }
        if ints > MAX_INT_FACTS {
            return Err(GoapDefError::TooMany {
                kind: "int facts",
                count: ints,
                max: MAX_INT_FACTS,
            });
        }
        if self.actions.len() > MAX_GOAP_ACTIONS {
            return Err(GoapDefError::TooMany {
                kind: "actions",
                count: self.actions.len(),
                max: MAX_GOAP_ACTIONS,
            });
        }
        if self.goals.len() > MAX_GOAP_GOALS {
            return Err(GoapDefError::TooMany {
                kind: "goals",
                count: self.goals.len(),
                max: MAX_GOAP_GOALS,
            });
        }
        let mut names: Vec<&str> = Vec::with_capacity(self.actions.len());
        for action in &self.actions {
            if action.name.is_empty() {
                return Err(GoapDefError::EmptyName { kind: "action" });
            }
            if names.contains(&action.name.as_str()) {
                return Err(GoapDefError::DuplicateName {
                    kind: "action",
                    name: action.name.clone(),
                });
            }
            names.push(&action.name);
            if !(action.cost.is_finite() && action.cost >= 0.0) {
                return Err(GoapDefError::BadCost {
                    action: action.name.clone(),
                    cost: action.cost.to_string(),
                });
            }
            if action.leaf.as_ref().is_some_and(String::is_empty) {
                return Err(GoapDefError::EmptyName { kind: "leaf" });
            }
            let owner = format!("action `{}`", action.name);
            check_conditions(&slots, &owner, &action.requires)?;
            let mut set: BTreeMap<&str, bool> = BTreeMap::new();
            for effect in &action.effects {
                let used = match effect {
                    GoapEffectDef::Set(..) => GoapFactKind::Bool,
                    GoapEffectDef::SetInt(..) | GoapEffectDef::Add(..) => GoapFactKind::Int,
                };
                slot_of(&slots, &owner, effect.fact(), used)?;
                if let GoapEffectDef::Set(fact, value) = effect
                    && set
                        .insert(fact.as_str(), *value)
                        .is_some_and(|before| before != *value)
                {
                    return Err(GoapDefError::Conflicting {
                        owner: format!("{owner} effects"),
                        fact: fact.clone(),
                    });
                }
            }
        }
        let mut goals: Vec<&str> = Vec::with_capacity(self.goals.len());
        for goal in &self.goals {
            if goal.name.is_empty() {
                return Err(GoapDefError::EmptyName { kind: "goal" });
            }
            if goals.contains(&goal.name.as_str()) {
                return Err(GoapDefError::DuplicateName {
                    kind: "goal",
                    name: goal.name.clone(),
                });
            }
            goals.push(&goal.name);
            if !goal.priority.is_finite() {
                return Err(GoapDefError::BadPriority {
                    goal: goal.name.clone(),
                });
            }
            let owner = format!("goal `{}`", goal.name);
            check_conditions(&slots, &owner, &goal.conditions)?;
            for (fact, weight) in &goal.weights {
                let bad = |why| GoapDefError::BadWeight {
                    goal: goal.name.clone(),
                    fact: fact.clone(),
                    why,
                };
                if !(weight.is_finite() && *weight > 0.0) {
                    return Err(bad("a weight is a finite number above 0"));
                }
                if !goal.conditions.iter().any(|c| c.fact() == fact) {
                    return Err(bad("the goal has no condition on this fact"));
                }
            }
        }
        Ok(slots)
    }

    /// Builds the runtime planner and fact table (the brief's `compile`): see the module docs for the
    /// index rule.
    ///
    /// # Errors
    ///
    /// The errors of [`GoapDef::validate`].
    pub fn compile(&self) -> Result<(Planner, FactTable), GoapDefError> {
        let built = self.build()?;
        Ok((built.planner, built.facts))
    }

    /// Builds the whole runtime asset: the planner, the fact table, the goals and each action's
    /// leaf.
    ///
    /// # Errors
    ///
    /// The errors of [`GoapDef::validate`].
    pub fn compile_asset(&self) -> Result<GoapAsset, GoapDefError> {
        let built = self.build()?;
        Ok(GoapAsset {
            name: self.name.clone(),
            planner: Arc::new(built.planner),
            facts: built.facts,
            goals: built.goals,
            leaves: self.actions.iter().map(|a| a.leaf.clone()).collect(),
        })
    }

    fn build(&self) -> Result<Built, GoapDefError> {
        let slots = self.fact_slots()?;
        let mut facts = FactTable::new();
        for fact in &self.facts {
            // The caps were checked above, so registration cannot run out of room.
            let _ = match fact.kind {
                GoapFactKind::Bool => facts.add_bool(fact.name.clone()),
                GoapFactKind::Int => facts.add_int(fact.name.clone()),
            };
        }
        let index = |name: &str| slots.get(name).map_or(0, |slot| slot.index);
        let actions: Vec<Action> = self
            .actions
            .iter()
            .map(|def| {
                let mut action = Action::new(def.name.clone(), def.cost);
                for cond in &def.requires {
                    action = match cond {
                        GoapCondDef::Is(fact, value) => action.requires(index(fact), *value),
                        GoapCondDef::Int(fact, cmp, value) => action.requires_int(IntCondition::new(
                            int_fact(index(fact)),
                            cmp.runtime(),
                            *value,
                        )),
                    };
                }
                for effect in &def.effects {
                    action = match effect {
                        GoapEffectDef::Set(fact, value) => action.sets(index(fact), *value),
                        GoapEffectDef::SetInt(fact, value) => action.sets_int(int_fact(index(fact)), *value),
                        GoapEffectDef::Add(fact, delta) => action.adds_int(int_fact(index(fact)), *delta),
                    };
                }
                action
            })
            .collect();
        // Every rule `Action::is_valid` checks was checked above; a planner refusing anyway is a bug,
        // reported rather than hidden.
        let planner = Planner::try_new(actions)
            .map_err(|e| GoapDefError::Write(format!("the planner refused the compiled actions: {e}")))?;
        let goals = self
            .goals
            .iter()
            .map(|def| {
                let mut goal = Goal::new();
                for cond in &def.conditions {
                    let weight = def.weights.get(cond.fact()).copied().unwrap_or(1.0);
                    goal = match cond {
                        GoapCondDef::Is(fact, value) => {
                            let goal = goal.require(index(fact), *value);
                            if def.weights.contains_key(fact.as_str()) {
                                goal.with_weight(index(fact), weight)
                            } else {
                                goal
                            }
                        }
                        GoapCondDef::Int(fact, cmp, value) => goal.require_int_weighted(
                            IntCondition::new(int_fact(index(fact)), cmp.runtime(), *value),
                            weight,
                        ),
                    };
                }
                GoapGoal {
                    name: def.name.clone(),
                    priority: def.priority,
                    goal,
                }
            })
            .collect();
        Ok(Built {
            planner,
            facts,
            goals,
        })
    }
}

/// What [`GoapDef::compile`] and [`GoapDef::compile_asset`] share.
struct Built {
    planner: Planner,
    facts: FactTable,
    goals: Vec<GoapGoal>,
}

/// An integer fact index as the runtime's `u8` (always under [`MAX_INT_FACTS`] after validation).
fn int_fact(index: usize) -> u8 {
    u8::try_from(index).unwrap_or(u8::MAX)
}

fn slot_of(
    slots: &BTreeMap<&str, Slot>,
    owner: &str,
    fact: &str,
    used: GoapFactKind,
) -> Result<Slot, GoapDefError> {
    let slot = slots
        .get(fact)
        .copied()
        .ok_or_else(|| GoapDefError::UnknownFact {
            owner: owner.to_string(),
            fact: fact.to_string(),
        })?;
    if slot.kind != used {
        return Err(GoapDefError::FactKindMismatch {
            owner: owner.to_string(),
            fact: fact.to_string(),
            used: used.name(),
            declared: slot.kind.name(),
        });
    }
    Ok(slot)
}

fn check_conditions(
    slots: &BTreeMap<&str, Slot>,
    owner: &str,
    conditions: &[GoapCondDef],
) -> Result<(), GoapDefError> {
    let mut seen: BTreeMap<&str, bool> = BTreeMap::new();
    for cond in conditions {
        match cond {
            GoapCondDef::Is(fact, value) => {
                slot_of(slots, owner, fact, GoapFactKind::Bool)?;
                if seen
                    .insert(fact.as_str(), *value)
                    .is_some_and(|before| before != *value)
                {
                    return Err(GoapDefError::Conflicting {
                        owner: owner.to_string(),
                        fact: fact.clone(),
                    });
                }
            }
            GoapCondDef::Int(fact, _, _) => {
                slot_of(slots, owner, fact, GoapFactKind::Int)?;
            }
        }
    }
    Ok(())
}

/// One compiled goal.
#[derive(Debug, Clone, PartialEq)]
pub struct GoapGoal {
    /// Its name.
    pub name: String,
    /// Its priority.
    pub priority: f32,
    /// The runtime goal.
    pub goal: Goal,
}

/// A compiled `.goap.ron`: what a [`crate::GoapAgent`] runs.
#[derive(Debug, Clone)]
pub struct GoapAsset {
    name: String,
    planner: Arc<Planner>,
    facts: FactTable,
    goals: Vec<GoapGoal>,
    leaves: Vec<Option<String>>,
}

impl GoapAsset {
    /// The file's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The planner, shared by every agent on this asset (and with it the plan cache).
    #[must_use]
    pub fn planner(&self) -> &Arc<Planner> {
        &self.planner
    }

    /// The fact table.
    #[must_use]
    pub fn facts(&self) -> &FactTable {
        &self.facts
    }

    /// The goals, in declaration order.
    #[must_use]
    pub fn goals(&self) -> &[GoapGoal] {
        &self.goals
    }

    /// The goal named `name`.
    #[must_use]
    pub fn goal(&self, name: &str) -> Option<&GoapGoal> {
        self.goals.iter().find(|g| g.name == name)
    }

    /// The leaf of action `index` (planner order).
    #[must_use]
    pub fn leaf(&self, index: usize) -> Option<&str> {
        self.leaves.get(index).and_then(Option::as_deref)
    }

    /// The goal an agent in `state` works toward when it names none: the highest-priority goal that
    /// `state` does not satisfy, ties to the earlier declaration. `None` when every goal holds (or
    /// there are none).
    #[must_use]
    pub fn pick_goal(&self, state: &WorldState) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (index, goal) in self.goals.iter().enumerate() {
            if goal.goal.is_satisfied_by(state) {
                continue;
            }
            if best.is_none_or(|b| goal.priority > self.goals[b].priority) {
                best = Some(index);
            }
        }
        best
    }

    /// A world state from named values (`true`/`false` read as `1`/`0` for a boolean, any non-zero
    /// is `true`; integers are clamped to `i32`). Facts left out read as `false` / `0`.
    ///
    /// # Errors
    ///
    /// [`GoapDefError::UnknownFact`] for a name the table does not declare.
    pub fn state_from(&self, values: &[(String, i64)]) -> Result<WorldState, GoapDefError> {
        let mut state = WorldState::new();
        for (name, value) in values {
            if let Some(index) = self.facts.bool_index(name) {
                let _ = state.set(index, *value != 0);
            } else if let Some(index) = self.facts.int_index(name) {
                let clamped = (*value).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                let _ = state.set_int(index, i32::try_from(clamped).unwrap_or_default());
            } else {
                return Err(GoapDefError::UnknownFact {
                    owner: "the start state".into(),
                    fact: name.clone(),
                });
            }
        }
        Ok(state)
    }
}

/// The `.goap.ron` migration chain. Empty: version 1 is the first published shape.
#[must_use]
pub fn goap_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Serde field-list fingerprint of `.goap.ron` (hashed by `cargo xtask check-formats`): the fields of
/// every struct, then the spellings of the enums.
#[must_use]
pub fn goap_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<GoapDef>(),
        serde_field_names::<GoapFactDef>(),
        serde_field_names::<GoapActionDef>(),
        serde_field_names::<GoapGoalDef>(),
        serde_variant_names::<GoapFactKind>(),
        serde_variant_names::<GoapCmp>(),
        serde_variant_names::<GoapCondDef>(),
        serde_variant_names::<GoapEffectDef>(),
    ])
}

/// The `.goap.ron` migrator: a file at [`GOAP_FORMAT_VERSION`] is returned unchanged; any other
/// version is refused. Future versions chain their rewrites here (`docs/specs/12` § 4a).
///
/// # Errors
///
/// [`GoapDefError::Parse`], [`GoapDefError::TextTooLarge`], [`GoapDefError::NewerVersion`] or
/// [`GoapDefError::UnsupportedVersion`].
pub fn migrate_goap_ron(text: &str) -> Result<String, GoapDefError> {
    version_check(read_header(text)?.format_version)?;
    Ok(text.to_string())
}

// -- Loading and hot reload -----------------------------------------------------------------------

/// Why a definition is not in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoapLoadError {
    /// `bad_path`, `definition_not_found`, or a [`GoapDefError::code`].
    pub reason: &'static str,
    /// Human-readable detail.
    pub detail: String,
}

/// One `.goap.ron` file.
#[derive(Debug, Clone, Default)]
pub struct GoapDefSlot {
    /// The definition in use (kept when a reload fails).
    pub definition: Option<Arc<GoapDef>>,
    /// Its compiled asset.
    pub asset: Option<Arc<GoapAsset>>,
    /// Bumped on every applied load.
    pub generation: u64,
    /// The last failure, cleared by a load that works.
    pub error: Option<GoapLoadError>,
}

/// The loaded `.goap.ron` files, by path under `assets/`.
#[derive(Resource, Debug, Default)]
pub struct GoapDefs {
    slots: BTreeMap<String, GoapDefSlot>,
}

impl GoapDefs {
    /// The slot of `path`.
    #[must_use]
    pub fn slot(&self, path: &str) -> Option<&GoapDefSlot> {
        self.slots.get(path)
    }

    /// Every slot, sorted by path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &GoapDefSlot)> {
        self.slots.iter().map(|(path, slot)| (path.as_str(), slot))
    }

    /// Compiles `definition`, puts it at `path` and returns its generation. Agents on `path` rebind on
    /// the next frame and replan on the next fixed step.
    ///
    /// # Errors
    ///
    /// The errors of [`GoapDef::compile_asset`]; the slot is unchanged.
    pub fn insert(&mut self, path: impl Into<String>, definition: GoapDef) -> Result<u64, GoapDefError> {
        let asset = definition.compile_asset()?;
        let slot = self.slots.entry(path.into()).or_default();
        slot.definition = Some(Arc::new(definition));
        slot.asset = Some(Arc::new(asset));
        slot.generation += 1;
        slot.error = None;
        Ok(slot.generation)
    }

    fn fail(&mut self, path: &str, reason: &'static str, detail: String) {
        tracing::warn!(target: "regia_ai", path, reason, "goap definition not loaded: {detail}");
        self.slots.entry(path.to_string()).or_default().error = Some(GoapLoadError { reason, detail });
    }
}

/// Whether `path` stays under `assets/`: relative, no `..`, no root or prefix.
fn confined(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Reads the `.goap.ron` at `path` (under `assets/`) into [`GoapDefs`], through the project's VFS and
/// asset server (its cooked payload when there is no source), and returns whether a definition is in
/// use. A failed read keeps what was there and records why in [`GoapDefSlot::error`].
pub fn load_goap_definition(world: &mut World, path: &str) -> bool {
    let _span = tracing::debug_span!(target: "regia_ai", "goap_definition_load").entered();
    if !world.contains_resource::<GoapDefs>() {
        world.init_resource::<GoapDefs>();
    }
    if !confined(path) {
        world.resource_mut::<GoapDefs>().fail(
            path,
            "bad_path",
            "the path must stay under assets/".to_string(),
        );
        return false;
    }
    let read = read_table(world, path, GOAP_TYPE_PATH);
    let mut defs = world.resource_mut::<GoapDefs>();
    let text = match read {
        Ok(TableBytes::Text(text)) => Ok(text),
        Ok(TableBytes::Cooked(bytes)) => String::from_utf8(bytes)
            .map_err(|_| ("definition_not_found", "the entry is not UTF-8".to_string())),
        Err(detail) => Err(("definition_not_found", detail)),
    };
    let parsed = text.and_then(|text| GoapDef::from_ron(&text).map_err(|e| (e.code(), e.to_string())));
    match parsed.and_then(|def| defs.insert(path, def).map_err(|e| (e.code(), e.to_string()))) {
        Ok(_) => true,
        Err((reason, detail)) => {
            defs.fail(path, reason, detail);
            defs.slot(path).is_some_and(|slot| slot.asset.is_some())
        }
    }
}

/// The slot whose file `changed` is (the rule `.utility.ron` hot reload uses, ADR-7559): under the
/// project's `assets/` the exact relative path; elsewhere the longest slot path `changed` ends with.
fn changed_slot<'a>(defs: &'a GoapDefs, assets: Option<&Path>, changed: &Path) -> Option<&'a str> {
    if let Some(relative) = assets.and_then(|assets| changed.strip_prefix(assets).ok()) {
        return defs
            .iter()
            .map(|(path, _)| path)
            .find(|path| Path::new(path) == relative);
    }
    defs.iter()
        .map(|(path, _)| path)
        .filter(|path| confined(path) && changed.ends_with(Path::new(path)))
        .max_by_key(|path| Path::new(path).components().count())
}

/// `PreUpdate` (exclusive), once per frame before the fixed steps: reads a changed `.goap.ron` again
/// and hands every agent on a path the newest generation. Allocates only when something changed.
#[tracing::instrument(skip_all, target = "regia_ai", name = "goap_sync")]
pub(crate) fn goap_sync(
    world: &mut World,
    query: &mut QueryState<(Entity, &crate::GoapAgent)>,
    mut changes: Local<MessageCursor<SourceAssetChanged>>,
    mut todo: Local<Vec<(Entity, String)>>,
) {
    let mut reload: Vec<String> = Vec::new();
    if let Some(messages) = world.get_resource::<Messages<SourceAssetChanged>>() {
        let mut assets: Option<Option<std::path::PathBuf>> = None;
        for change in changes.read(messages) {
            let is_definition = change
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.to_ascii_lowercase().ends_with(GOAP_SUFFIX));
            if !is_definition {
                continue;
            }
            let assets = assets.get_or_insert_with(|| {
                world
                    .get_resource::<regia_asset::AssetServer>()
                    .map(|server| server.project_root().join("assets"))
            });
            if let Some(path) = changed_slot(world.resource::<GoapDefs>(), assets.as_deref(), &change.path)
                && !reload.iter().any(|p| p == path)
            {
                reload.push(path.to_string());
            }
        }
    }
    for path in reload {
        load_goap_definition(world, &path);
    }
    todo.clear();
    let defs = world.resource::<GoapDefs>();
    for (entity, agent) in query.iter(world) {
        if agent.path.is_empty() {
            continue;
        }
        let slot = defs.slot(&agent.path);
        let usable = slot.is_none_or(|slot| slot.asset.is_some());
        if usable
            && (!agent.is_bound_to(&agent.path) || slot.is_some_and(|s| s.generation != agent.generation()))
        {
            todo.push((entity, agent.path.clone()));
        }
    }
    bind_agents(world, &mut todo);
}

/// `FixedUpdate` (exclusive), before the plans: binds an agent spawned since the last step, so its
/// first search does not wait for the next frame.
pub(crate) fn goap_bind(
    world: &mut World,
    query: &mut QueryState<(Entity, &crate::GoapAgent), Added<crate::GoapAgent>>,
    mut todo: Local<Vec<(Entity, String)>>,
) {
    todo.clear();
    for (entity, agent) in query.iter(world) {
        if !agent.path.is_empty() && !agent.is_bound_to(&agent.path) {
            todo.push((entity, agent.path.clone()));
        }
    }
    bind_agents(world, &mut todo);
}

fn bind_agents(world: &mut World, todo: &mut Vec<(Entity, String)>) {
    for (entity, path) in todo.drain(..) {
        if world.resource::<GoapDefs>().slot(&path).is_none() {
            load_goap_definition(world, &path);
        }
        let Some((asset, generation)) = world
            .resource::<GoapDefs>()
            .slot(&path)
            .and_then(|slot| slot.asset.clone().map(|asset| (asset, slot.generation)))
        else {
            continue;
        };
        if let Some(mut agent) = world.get_mut::<crate::GoapAgent>(entity)
            && (agent.generation() != generation || !agent.is_bound_to(&path))
        {
            agent.bind_asset(&path, asset, generation);
        }
    }
}
