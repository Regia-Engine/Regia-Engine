// SPDX-License-Identifier: MPL-2.0
//! Crowd brains as data: `.crowdbrain.ron` v1 (registry `crowd-brain`, `docs/formats/crowds.md` § 2).
//!
//! A brain is a fuzzy-logic decision graph: inputs bind a channel to named membership terms, rules combine
//! terms into a firing strength, and outputs turn the strengths into an action, a goal mode or a number.
//! This module holds the file types, the checks and the canonical writer. It does not evaluate a brain.
//!
//! [`CrowdBrainDef::from_ron`] returns only files that pass [`CrowdBrainDef::validate`], and
//! [`CrowdBrainDef::to_ron_string`] writes only such files, so a saved file always loads.

use std::collections::BTreeSet;

use regia_asset::authored::{AuthoredError, AuthoredFormat};
use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes};
use serde::{Deserialize, Serialize};

/// The registry name of the format.
pub const CROWD_BRAIN_FORMAT: &str = "crowd-brain";
/// The `.crowdbrain.ron` version this build reads and writes.
pub const CROWD_BRAIN_FORMAT_VERSION: u32 = 1;
/// The file suffix.
pub const CROWD_BRAIN_SUFFIX: &str = ".crowdbrain.ron";

/// Most variables in a brain, the reserved ones included.
pub const MAX_BRAIN_VARS: usize = 16;
/// Most inputs in a brain.
pub const MAX_BRAIN_INPUTS: usize = 32;
/// Most membership terms over all inputs. One input or output has at most [`MAX_TERMS_PER_SET`].
pub const MAX_BRAIN_TERMS: usize = 128;
/// Most membership terms in one input or one output.
pub const MAX_TERMS_PER_SET: usize = 16;
/// Most outputs in a brain.
pub const MAX_BRAIN_OUTPUTS: usize = 16;
/// Most rules in a brain.
pub const MAX_BRAIN_RULES: usize = 128;
/// Most consequents in one rule.
pub const MAX_RULE_CONSEQUENTS: usize = 8;
/// Deepest antecedent expression; a single term has depth 1.
pub const MAX_EXPR_DEPTH: usize = 16;
/// Most expression nodes in one antecedent.
pub const MAX_EXPR_NODES: usize = 256;
/// Additive layer slots a brain can drive.
pub const MAX_BRAIN_ADDITIVES: u8 = 4;
/// The action every brain has without declaring it.
pub const LOCOMOTION_ACTION: &str = "locomotion";

/// Variable names with a fixed register: the position in this list is the register.
pub const RESERVED_BRAIN_VARS: [&str; 4] = ["health_norm", "stamina_norm", "morale", "alertness"];

/// Channels an input can name directly. `var.<name>`, `action.<name>` and `goal_mode.<Mode>` are the other forms.
pub const BUILTIN_BRAIN_CHANNELS: [&str; 24] = [
    "threat_distance",
    "threat_bearing_rad",
    "threat_confidence",
    "has_sight_target",
    "ally_density",
    "crowd_density",
    "nearest_neighbor_dist",
    "sound_intensity",
    "sound_bearing_rad",
    "has_sound",
    "health_norm",
    "stamina_norm",
    "morale",
    "alertness",
    "time_in_action",
    "goal_distance",
    "goal_bearing_rad",
    "has_goal",
    "at_goal",
    "formation_offset_dist",
    "slope_deg",
    "height_y",
    "nav_area_cost",
    "cover_available",
];

const FORMAT: AuthoredFormat = AuthoredFormat {
    name: CROWD_BRAIN_FORMAT,
    version: CROWD_BRAIN_FORMAT_VERSION,
    max_bytes: 1 << 20,
    version_code: "crowd_brain_version",
    parse_code: "crowd_brain_parse",
    invalid_code: "crowd_brain_invalid",
};

/// What the steering does with the agent's goal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GoalModeDef {
    /// Stay in place.
    #[default]
    Hold,
    /// Move toward the target.
    FollowTarget,
    /// Move away from the target.
    FleeTarget,
    /// Follow the assigned flow field.
    FollowFlowField,
    /// Move to the goal position.
    MoveToGoal,
    /// Keep the assigned formation slot.
    HoldFormation,
    /// Move to a free smart object.
    SeekSmartObject,
}

impl GoalModeDef {
    /// Every mode, in index order.
    pub const ALL: [Self; 7] = [
        Self::Hold,
        Self::FollowTarget,
        Self::FleeTarget,
        Self::FollowFlowField,
        Self::MoveToGoal,
        Self::HoldFormation,
        Self::SeekSmartObject,
    ];

    /// The mode's name in a file, also the `<Mode>` of a `goal_mode.<Mode>` channel.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hold => "Hold",
            Self::FollowTarget => "FollowTarget",
            Self::FleeTarget => "FleeTarget",
            Self::FollowFlowField => "FollowFlowField",
            Self::MoveToGoal => "MoveToGoal",
            Self::HoldFormation => "HoldFormation",
            Self::SeekSmartObject => "SeekSmartObject",
        }
    }

    /// The mode called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }
}

/// A `.crowdbrain.ron` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrowdBrainDef {
    /// [`CROWD_BRAIN_FORMAT_VERSION`].
    pub format_version: u32,
    /// The brain's name.
    pub name: String,
    /// Free text for authors. The runtime does not read it.
    #[serde(default)]
    pub description: String,
    /// Base seed, mixed with the agent ID.
    #[serde(default)]
    pub seed: u64,
    /// Added to the current action's score, in `[0, 1]`.
    #[serde(default = "default_commitment_bonus")]
    pub commitment_bonus: f32,
    /// Below this score a discrete output keeps its value, in `[0, 1]`.
    #[serde(default = "default_min_activation")]
    pub min_activation: f32,
    /// The action an agent starts with.
    #[serde(default = "default_action")]
    pub default_action: String,
    /// The goal mode an agent starts with.
    #[serde(default)]
    pub default_goal_mode: GoalModeDef,
    /// Per-agent variables.
    #[serde(default)]
    pub vars: Vec<BrainVarDef>,
    /// Inputs and their membership terms.
    pub inputs: Vec<BrainInputDef>,
    /// Outputs.
    pub outputs: Vec<BrainOutputDef>,
    /// Rules, evaluated in order.
    pub rules: Vec<BrainRuleDef>,
}

/// One per-agent variable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrainVarDef {
    /// Unique name of `[a-z0-9_]`, at most 48 bytes. [`RESERVED_BRAIN_VARS`] have fixed registers.
    pub name: String,
    /// Value at spawn, inside `min..=max`.
    #[serde(default)]
    pub default: f32,
    /// Lower bound.
    #[serde(default)]
    pub min: f32,
    /// Upper bound, greater than `min`.
    #[serde(default = "one")]
    pub max: f32,
}

/// One input: a channel and the terms it is read through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrainInputDef {
    /// Unique name.
    pub name: String,
    /// A built-in channel, `var.<name>`, `action.<name>` or `goal_mode.<Mode>`.
    pub channel: String,
    /// The terms, with unique names.
    pub terms: Vec<FuzzyTermDef>,
}

/// One named membership function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuzzyTermDef {
    /// Unique inside its input or output.
    pub name: String,
    /// The function.
    pub shape: MembershipShape,
}

/// A membership function from a value to a degree in `[0, 1]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum MembershipShape {
    /// Rises from `a` to `b` and falls to `c`; `a <= b <= c` and `a < c`.
    Triangular(f32, f32, f32),
    /// Rises from `a` to `b`, stays at 1 to `c` and falls to `d`; `a <= b <= c <= d` and `a < d`.
    Trapezoid(f32, f32, f32, f32),
    /// 0 up to `a`, 1 from `b`; `a < b`.
    RampUp(f32, f32),
    /// 1 up to `a`, 0 from `b`; `a < b`.
    RampDown(f32, f32),
    /// A bell curve with this mean and this sigma; sigma above 0.
    Gaussian(f32, f32),
    /// The same degree everywhere, in `[0, 1]`.
    Constant(f32),
}

/// One output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrainOutputDef {
    /// Unique name.
    pub name: String,
    /// What the output drives.
    pub target: BrainOutputTarget,
    /// How the rule strengths become one value.
    #[serde(default)]
    pub defuzz: DefuzzMethod,
    /// Lower bound of a continuous output.
    #[serde(default)]
    pub min: f32,
    /// Upper bound of a continuous output, not below `min`.
    #[serde(default = "one")]
    pub max: f32,
    /// The value when no rule fires, inside `min..=max`.
    #[serde(default)]
    pub default_value: f32,
    /// Output terms. Required for [`DefuzzMethod::MamdaniCentroid16`] and refused for the other methods.
    #[serde(default)]
    pub terms: Vec<FuzzyTermDef>,
}

/// What an output drives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrainOutputTarget {
    /// The motion-tree state.
    Action,
    /// Wanted speed in m/s, in `[0, 30]`.
    DesiredSpeed,
    /// Turn in radians per step, in `[-pi, pi]`.
    HeadingDelta,
    /// The goal mode.
    GoalMode,
    /// The weight of an additive layer slot, in `[0, 1]`. The slot is `0..=3`.
    AdditiveWeight(u8),
    /// Writes the variable.
    VarAssign(String),
    /// Changes the variable by this much per second.
    VarRate(String),
}

impl BrainOutputTarget {
    /// Whether the output picks one class instead of a number.
    #[must_use]
    pub const fn is_discrete(&self) -> bool {
        matches!(self, Self::Action | Self::GoalMode)
    }
}

/// How the rule strengths of an output become one value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DefuzzMethod {
    /// The strength-weighted mean of the rules' values (Takagi-Sugeno, zero order).
    #[default]
    SugenoWeightedAverage,
    /// The centroid of the clipped output terms over 16 samples (Mamdani).
    MamdaniCentroid16,
    /// The class with the highest score. For [`BrainOutputTarget::Action`] and [`BrainOutputTarget::GoalMode`].
    WinnerTakeAll,
}

/// One rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrainRuleDef {
    /// An optional label.
    #[serde(default)]
    pub name: String,
    /// Multiplies the firing strength, in `[0, 10]`.
    #[serde(default = "one")]
    pub weight: f32,
    /// The condition.
    pub when: FuzzyExpr,
    /// What the rule votes for.
    pub then: Vec<RuleConsequent>,
}

/// A fuzzy condition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FuzzyExpr {
    /// The degree of an input's term: `Term("input", "term")`.
    Term(String, String),
    /// One minus the child.
    Not(Box<FuzzyExpr>),
    /// The smallest child. At least two children.
    AndMin(Vec<FuzzyExpr>),
    /// The product of the children. At least two children.
    AndProd(Vec<FuzzyExpr>),
    /// The largest child. At least two children.
    OrMax(Vec<FuzzyExpr>),
    /// The probabilistic sum of the children. At least two children.
    OrProbSum(Vec<FuzzyExpr>),
}

/// One vote of a rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuleConsequent {
    /// A value for a [`DefuzzMethod::SugenoWeightedAverage`] output: `Scalar("output", 1.0)`.
    Scalar(String, f32),
    /// A term of a [`DefuzzMethod::MamdaniCentroid16`] output: `Term("output", "term")`.
    Term(String, String),
    /// An action, for the [`BrainOutputTarget::Action`] output.
    Action(String),
    /// A goal mode, for the [`BrainOutputTarget::GoalMode`] output.
    GoalMode(GoalModeDef),
}

fn default_commitment_bonus() -> f32 {
    0.05
}

fn default_min_activation() -> f32 {
    0.01
}

fn default_action() -> String {
    LOCOMOTION_ACTION.to_owned()
}

fn one() -> f32 {
    1.0
}

impl CrowdBrainDef {
    /// Reads and validates a `.crowdbrain.ron` text.
    ///
    /// # Errors
    /// `crowd_brain_version`, `crowd_brain_parse` or `crowd_brain_invalid`.
    pub fn from_ron(text: &str) -> Result<Self, AuthoredError> {
        let def: Self = FORMAT.read(text)?;
        def.validate()?;
        Ok(def)
    }

    /// The canonical text. Reading it back gives an equal value and writing that gives the same bytes.
    ///
    /// # Errors
    /// The error [`Self::validate`] reports: an invalid value is not written.
    pub fn to_ron_string(&self) -> Result<String, AuthoredError> {
        self.validate()?;
        FORMAT.write(self)
    }

    /// The actions the brain can choose: [`LOCOMOTION_ACTION`] and every action a rule votes for.
    #[must_use]
    pub fn declared_actions(&self) -> BTreeSet<&str> {
        let voted = self
            .rules
            .iter()
            .flat_map(|rule| &rule.then)
            .filter_map(|then| match then {
                RuleConsequent::Action(action) => Some(action.as_str()),
                _ => None,
            });
        std::iter::once(LOCOMOTION_ACTION).chain(voted).collect()
    }

    /// Checks every rule of `docs/formats/crowds.md` § 2.3.
    ///
    /// # Errors
    /// `crowd_brain_version` or `crowd_brain_invalid` with the path of the refused field.
    pub fn validate(&self) -> Result<(), AuthoredError> {
        FORMAT.check_version_number(self.format_version)?;
        FORMAT.check_name("name", &self.name)?;
        FORMAT.check_range("commitment_bonus", self.commitment_bonus, 0.0, 1.0)?;
        FORMAT.check_range("min_activation", self.min_activation, 0.0, 1.0)?;
        FORMAT.check_count("inputs", self.inputs.len(), 1, MAX_BRAIN_INPUTS)?;
        FORMAT.check_count("outputs", self.outputs.len(), 1, MAX_BRAIN_OUTPUTS)?;
        FORMAT.check_count("rules", self.rules.len(), 1, MAX_BRAIN_RULES)?;
        self.check_vars()?;
        let actions = self.declared_actions();
        if !actions.contains(self.default_action.as_str()) {
            return Err(FORMAT.invalid(
                "default_action",
                format!(
                    "{:?} is neither `locomotion` nor an action of a rule",
                    self.default_action
                ),
            ));
        }
        self.check_inputs(&actions)?;
        self.check_outputs()?;
        for (index, rule) in self.rules.iter().enumerate() {
            self.check_rule(&format!("rules[{index}]"), rule)?;
        }
        Ok(())
    }

    fn check_vars(&self) -> Result<(), AuthoredError> {
        FORMAT.check_count("vars", self.vars.len(), 0, MAX_BRAIN_VARS)?;
        FORMAT.check_unique_names(self.vars.iter().map(|v| v.name.as_str()), |i| {
            format!("vars[{i}].name")
        })?;
        let free = self
            .vars
            .iter()
            .filter(|v| !RESERVED_BRAIN_VARS.contains(&v.name.as_str()))
            .count();
        FORMAT.check_count(
            "vars (without the reserved names)",
            free,
            0,
            MAX_BRAIN_VARS - RESERVED_BRAIN_VARS.len(),
        )?;
        for (index, var) in self.vars.iter().enumerate() {
            let at = format!("vars[{index}]");
            let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
            if var.name.len() > 48 || !var.name.bytes().all(plain) {
                return Err(FORMAT.invalid(
                    format!("{at}.name"),
                    format!("{:?} must be at most 48 characters of a-z, 0-9 and _", var.name),
                ));
            }
            FORMAT.check_finite(&format!("{at}.min"), var.min)?;
            FORMAT.check_finite(&format!("{at}.max"), var.max)?;
            if var.min >= var.max {
                return Err(FORMAT.invalid(format!("{at}.max"), "must be greater than min"));
            }
            FORMAT.check_range(&format!("{at}.default"), var.default, var.min, var.max)?;
        }
        Ok(())
    }

    fn has_var(&self, name: &str) -> bool {
        self.vars.iter().any(|v| v.name == name)
    }

    fn check_inputs(&self, actions: &BTreeSet<&str>) -> Result<(), AuthoredError> {
        FORMAT.check_unique_names(self.inputs.iter().map(|i| i.name.as_str()), |i| {
            format!("inputs[{i}].name")
        })?;
        let mut total = 0;
        for (index, input) in self.inputs.iter().enumerate() {
            let at = format!("inputs[{index}]");
            let known = if let Some(var) = input.channel.strip_prefix("var.") {
                self.has_var(var)
            } else if let Some(action) = input.channel.strip_prefix("action.") {
                actions.contains(action)
            } else if let Some(mode) = input.channel.strip_prefix("goal_mode.") {
                GoalModeDef::from_name(mode).is_some()
            } else {
                BUILTIN_BRAIN_CHANNELS.contains(&input.channel.as_str())
            };
            if !known {
                return Err(FORMAT.invalid(
                    format!("{at}.channel"),
                    format!("unknown channel {:?}", input.channel),
                ));
            }
            check_terms(&format!("{at}.terms"), &input.terms)?;
            total += input.terms.len();
        }
        FORMAT.check_count("inputs (terms of all inputs)", total, 1, MAX_BRAIN_TERMS)
    }

    fn check_outputs(&self) -> Result<(), AuthoredError> {
        FORMAT.check_unique_names(self.outputs.iter().map(|o| o.name.as_str()), |i| {
            format!("outputs[{i}].name")
        })?;
        for (index, output) in self.outputs.iter().enumerate() {
            let at = format!("outputs[{index}]");
            self.check_output(&at, output)?;
            if self.outputs[..index]
                .iter()
                .any(|earlier| same_target(&earlier.target, &output.target))
            {
                return Err(FORMAT.invalid(
                    format!("{at}.target"),
                    "an earlier output already drives this target",
                ));
            }
        }
        Ok(())
    }

    fn check_output(&self, at: &str, output: &BrainOutputDef) -> Result<(), AuthoredError> {
        let (lo, hi) = match &output.target {
            BrainOutputTarget::Action | BrainOutputTarget::GoalMode => (f32::MIN, f32::MAX),
            BrainOutputTarget::DesiredSpeed => (0.0, 30.0),
            BrainOutputTarget::HeadingDelta => (-std::f32::consts::PI, std::f32::consts::PI),
            BrainOutputTarget::AdditiveWeight(slot) => {
                if *slot >= MAX_BRAIN_ADDITIVES {
                    return Err(FORMAT.invalid(
                        format!("{at}.target"),
                        format!("slot {slot} is outside 0..={}", MAX_BRAIN_ADDITIVES - 1),
                    ));
                }
                (0.0, 1.0)
            }
            BrainOutputTarget::VarAssign(var) | BrainOutputTarget::VarRate(var) => {
                if !self.has_var(var) {
                    return Err(FORMAT.invalid(format!("{at}.target"), format!("unknown variable {var:?}")));
                }
                (f32::MIN, f32::MAX)
            }
        };
        FORMAT.check_range(&format!("{at}.min"), output.min, lo, hi)?;
        FORMAT.check_range(&format!("{at}.max"), output.max, lo, hi)?;
        if output.min > output.max {
            return Err(FORMAT.invalid(format!("{at}.max"), "must not be below min"));
        }
        FORMAT.check_range(
            &format!("{at}.default_value"),
            output.default_value,
            output.min,
            output.max,
        )?;
        let discrete = output.target.is_discrete();
        if discrete != (output.defuzz == DefuzzMethod::WinnerTakeAll) {
            let wanted = if discrete {
                "an Action or GoalMode output needs WinnerTakeAll"
            } else {
                "WinnerTakeAll is for Action and GoalMode outputs"
            };
            return Err(FORMAT.invalid(format!("{at}.defuzz"), wanted));
        }
        if output.defuzz == DefuzzMethod::MamdaniCentroid16 {
            check_terms(&format!("{at}.terms"), &output.terms)
        } else if output.terms.is_empty() {
            Ok(())
        } else {
            Err(FORMAT.invalid(format!("{at}.terms"), "only MamdaniCentroid16 reads output terms"))
        }
    }

    fn check_rule(&self, at: &str, rule: &BrainRuleDef) -> Result<(), AuthoredError> {
        FORMAT.check_label(&format!("{at}.name"), &rule.name)?;
        FORMAT.check_range(&format!("{at}.weight"), rule.weight, 0.0, 10.0)?;
        let mut nodes = 0;
        self.check_expr(&format!("{at}.when"), &rule.when, 1, &mut nodes)?;
        FORMAT.check_count(&format!("{at}.then"), rule.then.len(), 1, MAX_RULE_CONSEQUENTS)?;
        for (index, then) in rule.then.iter().enumerate() {
            self.check_consequent(&format!("{at}.then[{index}]"), then)?;
        }
        Ok(())
    }

    fn check_expr(
        &self,
        at: &str,
        expr: &FuzzyExpr,
        depth: usize,
        nodes: &mut usize,
    ) -> Result<(), AuthoredError> {
        *nodes += 1;
        if depth > MAX_EXPR_DEPTH {
            return Err(FORMAT.invalid(at, format!("deeper than {MAX_EXPR_DEPTH} levels")));
        }
        if *nodes > MAX_EXPR_NODES {
            return Err(FORMAT.invalid(at, format!("more than {MAX_EXPR_NODES} nodes")));
        }
        match expr {
            FuzzyExpr::Term(input, term) => {
                let Some(def) = self.inputs.iter().find(|i| &i.name == input) else {
                    return Err(FORMAT.invalid(at, format!("unknown input {input:?}")));
                };
                if !def.terms.iter().any(|t| &t.name == term) {
                    return Err(FORMAT.invalid(at, format!("input {input:?} has no term {term:?}")));
                }
                Ok(())
            }
            FuzzyExpr::Not(child) => self.check_expr(at, child, depth + 1, nodes),
            FuzzyExpr::AndMin(children)
            | FuzzyExpr::AndProd(children)
            | FuzzyExpr::OrMax(children)
            | FuzzyExpr::OrProbSum(children) => {
                if children.len() < 2 {
                    return Err(FORMAT.invalid(at, "And and Or need at least two children"));
                }
                children
                    .iter()
                    .try_for_each(|child| self.check_expr(at, child, depth + 1, nodes))
            }
        }
    }

    fn check_consequent(&self, at: &str, then: &RuleConsequent) -> Result<(), AuthoredError> {
        let output = |name: &str, wanted: DefuzzMethod| {
            let found = self
                .outputs
                .iter()
                .find(|o| o.name == name)
                .ok_or_else(|| FORMAT.invalid(at, format!("unknown output {name:?}")))?;
            if found.defuzz != wanted {
                return Err(FORMAT.invalid(
                    at,
                    format!(
                        "output {name:?} uses {:?}, this form needs {wanted:?}",
                        found.defuzz
                    ),
                ));
            }
            Ok(found)
        };
        let needs = |target: &BrainOutputTarget| {
            if self.outputs.iter().any(|o| &o.target == target) {
                return Ok(());
            }
            Err(FORMAT.invalid(at, format!("the brain has no {target:?} output")))
        };
        match then {
            RuleConsequent::Scalar(name, value) => {
                output(name, DefuzzMethod::SugenoWeightedAverage)?;
                FORMAT.check_finite(at, *value)
            }
            RuleConsequent::Term(name, term) => {
                let found = output(name, DefuzzMethod::MamdaniCentroid16)?;
                if found.terms.iter().any(|t| &t.name == term) {
                    return Ok(());
                }
                Err(FORMAT.invalid(at, format!("output {name:?} has no term {term:?}")))
            }
            RuleConsequent::Action(action) => {
                FORMAT.check_name(at, action)?;
                needs(&BrainOutputTarget::Action)
            }
            RuleConsequent::GoalMode(_) => needs(&BrainOutputTarget::GoalMode),
        }
    }
}

/// Whether two outputs would write the same thing. Assigning and integrating one variable conflict.
fn same_target(a: &BrainOutputTarget, b: &BrainOutputTarget) -> bool {
    let var = |target: &BrainOutputTarget| match target {
        BrainOutputTarget::VarAssign(var) | BrainOutputTarget::VarRate(var) => Some(var.clone()),
        _ => None,
    };
    a == b || (var(a).is_some() && var(a) == var(b))
}

fn check_terms(at: &str, terms: &[FuzzyTermDef]) -> Result<(), AuthoredError> {
    FORMAT.check_count(at, terms.len(), 1, MAX_TERMS_PER_SET)?;
    FORMAT.check_unique_names(terms.iter().map(|t| t.name.as_str()), |i| {
        format!("{at}[{i}].name")
    })?;
    terms
        .iter()
        .enumerate()
        .try_for_each(|(index, term)| check_shape(&format!("{at}[{index}].shape"), term.shape))
}

fn check_shape(at: &str, shape: MembershipShape) -> Result<(), AuthoredError> {
    let ordered = |points: &[f32], strict: bool| {
        points.iter().try_for_each(|p| FORMAT.check_finite(at, *p))?;
        let sorted = points.windows(2).all(|w| w[0] <= w[1]);
        let wide = points.first() < points.last();
        if sorted && wide {
            return Ok(());
        }
        let rule = if strict {
            "the first point must be below the second"
        } else {
            "the points must rise, and the first must be below the last"
        };
        Err(FORMAT.invalid(at, rule))
    };
    match shape {
        MembershipShape::Triangular(a, b, c) => ordered(&[a, b, c], false),
        MembershipShape::Trapezoid(a, b, c, d) => ordered(&[a, b, c, d], false),
        MembershipShape::RampUp(a, b) | MembershipShape::RampDown(a, b) => ordered(&[a, b], true),
        MembershipShape::Gaussian(mean, sigma) => {
            FORMAT.check_finite(at, mean)?;
            FORMAT.check_positive(at, sigma)
        }
        MembershipShape::Constant(value) => FORMAT.check_range(at, value, 0.0, 1.0),
    }
}

/// Older versions a loader can read. Version 1 is the first, so there are none.
#[must_use]
pub fn crowd_brain_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Migrates a `.crowdbrain.ron` text to the current version. Version 1 text comes back unchanged.
///
/// # Errors
/// `crowd_brain_version` for every other version, `crowd_brain_parse` when there is no version.
pub fn migrate_crowd_brain_ron(text: &str) -> Result<String, AuthoredError> {
    FORMAT.check_version(text)?;
    Ok(text.to_owned())
}

/// The shape of the format, hashed by `cargo xtask check-formats`.
#[must_use]
pub fn crowd_brain_schema_fingerprint() -> String {
    join_field_lists(&[
        serde_field_names::<CrowdBrainDef>(),
        serde_field_names::<BrainVarDef>(),
        serde_field_names::<BrainInputDef>(),
        serde_field_names::<FuzzyTermDef>(),
        serde_field_names::<BrainOutputDef>(),
        serde_field_names::<BrainRuleDef>(),
        serde_variant_names::<GoalModeDef>(),
        serde_variant_names::<MembershipShape>(),
        serde_variant_shapes::<MembershipShape>(),
        serde_variant_names::<BrainOutputTarget>(),
        serde_variant_shapes::<BrainOutputTarget>(),
        serde_variant_names::<DefuzzMethod>(),
        serde_variant_names::<FuzzyExpr>(),
        serde_variant_shapes::<FuzzyExpr>(),
        serde_variant_names::<RuleConsequent>(),
        serde_variant_shapes::<RuleConsequent>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"(
    format_version: 1,
    name: "rifle",
    vars: [(name: "morale", default: 0.85), (name: "ammo", default: 1.0)],
    inputs: [
        (name: "threat", channel: "threat_distance", terms: [
            (name: "far", shape: RampUp(35.0, 60.0)),
            (name: "near", shape: Trapezoid(0.0, 0.0, 10.0, 30.0)),
        ]),
        (name: "firing", channel: "action.fire_burst", terms: [(name: "yes", shape: RampUp(0.0, 1.0))]),
        (name: "holding", channel: "goal_mode.Hold", terms: [(name: "yes", shape: Constant(1.0))]),
        (name: "ammo", channel: "var.ammo", terms: [(name: "low", shape: Gaussian(0.0, 0.2))]),
    ],
    outputs: [
        (name: "action", target: Action, defuzz: WinnerTakeAll),
        (name: "goal", target: GoalMode, defuzz: WinnerTakeAll),
        (name: "speed", target: DesiredSpeed, max: 5.5, default_value: 1.6),
        (name: "aim", target: AdditiveWeight(0), defuzz: MamdaniCentroid16, terms: [
            (name: "up", shape: Triangular(0.5, 1.0, 1.0)),
        ]),
        (name: "use", target: VarRate("ammo"), min: -1.0),
    ],
    rules: [
        // The current action is an input, so a rule can end it.
        (
            when: AndMin([Term("firing", "yes"), Term("threat", "far")]),
            then: [Action("locomotion"), Scalar("speed", 2.8)],
        ),
        (
            name: "open_fire",
            when: OrMax([Term("threat", "near"), Not(Term("ammo", "low"))]),
            then: [Action("fire_burst"), GoalMode(Hold), Term("aim", "up"), Scalar("use", -0.1)],
        ),
    ],
)"#;

    fn load(from: &str, to: &str) -> Result<CrowdBrainDef, AuthoredError> {
        assert!(SAMPLE.contains(from), "{from} is not in the sample");
        CrowdBrainDef::from_ron(&SAMPLE.replacen(from, to, 1))
    }

    /// Replaces `from` by `to` in the sample and checks that the result is refused at `path`.
    fn refused(from: &str, to: &str, path: &str) {
        match load(from, to) {
            Err(AuthoredError::Invalid {
                code, path: found, ..
            }) => {
                assert_eq!((code, found.as_str()), ("crowd_brain_invalid", path), "{to}");
            }
            other => panic!("{to}: {other:?}"),
        }
    }

    #[test]
    fn a_written_brain_reads_back_and_writes_the_same_bytes() {
        let brain = CrowdBrainDef::from_ron(SAMPLE).expect("the sample loads");
        let text = brain.to_ron_string().expect("writes");
        let back = CrowdBrainDef::from_ron(&text).expect("the written text loads");
        assert_eq!(back, brain);
        assert_eq!(back.to_ron_string().expect("writes"), text);
        assert_eq!(migrate_crowd_brain_ron(SAMPLE).expect("version 1"), SAMPLE);
    }

    #[test]
    fn left_out_fields_take_the_documented_defaults() {
        let brain = CrowdBrainDef::from_ron(SAMPLE).expect("the sample loads");
        assert_eq!((brain.seed, brain.description.as_str()), (0, ""));
        assert_eq!((brain.commitment_bonus, brain.min_activation), (0.05, 0.01));
        assert_eq!(brain.default_action, "locomotion");
        assert_eq!(brain.default_goal_mode, GoalModeDef::Hold);
        assert_eq!(
            (brain.vars[0].min, brain.vars[0].max, brain.rules[0].weight),
            (0.0, 1.0, 1.0)
        );
        assert_eq!(brain.outputs[2].defuzz, DefuzzMethod::SugenoWeightedAverage);
        assert_eq!((brain.outputs[0].min, brain.outputs[0].max), (0.0, 1.0));
    }

    #[test]
    fn version_and_shape_errors_have_their_own_codes() {
        let code = |from: &str, to: &str| load(from, to).map_err(|e| e.code());
        assert_eq!(
            code("format_version: 1", "format_version: 2"),
            Err("crowd_brain_version")
        );
        assert_eq!(
            code("format_version: 1", "format_version: 0"),
            Err("crowd_brain_version")
        );
        assert_eq!(
            code("name: \"rifle\"", "name: \"rifle\", speed: 1"),
            Err("crowd_brain_parse")
        );
        assert_eq!(code("default: 0.85", "initial: 0.85"), Err("crowd_brain_parse"));
        assert_eq!(
            code("RampUp(35.0, 60.0)", "Sigmoid(35.0, 60.0)"),
            Err("crowd_brain_parse")
        );
        assert!(migrate_crowd_brain_ron("(format_version: 2)").is_err());
        let mut brain = CrowdBrainDef::from_ron(SAMPLE).expect("the sample loads");
        brain.format_version = 2;
        assert_eq!(
            brain.to_ron_string().map_err(|e| e.code()),
            Err("crowd_brain_version")
        );
    }

    #[test]
    fn a_channel_names_a_known_source() {
        for (from, to) in [
            ("\"threat_distance\"", "\"threat_distanse\""),
            ("\"var.ammo\"", "\"var.fuel\""),
            ("\"action.fire_burst\"", "\"action.reload\""),
            ("\"goal_mode.Hold\"", "\"goal_mode.hold\""),
        ] {
            let error = load(from, to).expect_err(to).to_string();
            assert!(error.contains(to), "{error} does not name {to}");
        }
        assert!(load("action.fire_burst", "action.locomotion").is_ok());
        for channel in BUILTIN_BRAIN_CHANNELS {
            assert!(load("threat_distance", channel).is_ok(), "{channel}");
        }
        for mode in GoalModeDef::ALL {
            assert_eq!(GoalModeDef::from_name(mode.name()), Some(mode));
            assert!(load("goal_mode.Hold", &format!("goal_mode.{}", mode.name())).is_ok());
        }
    }

    #[test]
    fn values_out_of_range_are_refused_at_their_path() {
        refused("name: \"rifle\"", "name: \"\"", "name");
        refused("vars: [", "commitment_bonus: 1.5, vars: [", "commitment_bonus");
        refused("vars: [", "min_activation: NaN, vars: [", "min_activation");
        refused("vars: [", "default_action: \"reload\", vars: [", "default_action");
        refused(
            "name: \"ammo\", default",
            "name: \"Ammo\", default",
            "vars[1].name",
        );
        refused(
            "name: \"ammo\", default",
            "name: \"morale\", default",
            "vars[1].name",
        );
        refused("default: 0.85", "default: 1.85", "vars[0].default");
        refused("default: 0.85", "default: 0.85, min: 1.0", "vars[0].max");
        refused("name: \"firing\"", "name: \"threat\"", "inputs[1].name");
        refused("name: \"near\"", "name: \"far\"", "inputs[0].terms[1].name");
        for shape in [
            "RampUp(60.0, 35.0)",
            "RampDown(35.0, 35.0)",
            "Triangular(1.0, 3.0, 2.0)",
            "Triangular(1.0, 1.0, 1.0)",
            "Trapezoid(0.0, 2.0, 1.0, 3.0)",
            "Gaussian(1.0, 0.0)",
            "Constant(1.1)",
            "RampUp(0.0, inf)",
        ] {
            refused("RampUp(35.0, 60.0)", shape, "inputs[0].terms[0].shape");
        }
        refused("AdditiveWeight(0)", "AdditiveWeight(4)", "outputs[3].target");
        refused("VarRate(\"ammo\")", "VarRate(\"fuel\")", "outputs[4].target");
        refused(
            "VarRate(\"ammo\"), min: -1.0",
            "DesiredSpeed",
            "outputs[4].target",
        );
        refused("max: 5.5", "max: 31.0", "outputs[2].max");
        refused(
            "default_value: 1.6",
            "default_value: 6.0",
            "outputs[2].default_value",
        );
        refused(
            "DesiredSpeed,",
            "DesiredSpeed, defuzz: WinnerTakeAll,",
            "outputs[2].defuzz",
        );
        refused("Action, defuzz: WinnerTakeAll", "Action", "outputs[0].defuzz");
        refused("defuzz: MamdaniCentroid16, ", "", "outputs[3].terms");
        refused(
            "name: \"open_fire\",",
            "name: \"open_fire\", weight: 10.5,",
            "rules[1].weight",
        );
        refused(
            "Term(\"threat\", \"near\")",
            "Term(\"threat\", \"mid\")",
            "rules[1].when",
        );
        refused(
            "Term(\"threat\", \"near\")",
            "AndProd([Term(\"threat\", \"near\")])",
            "rules[1].when",
        );
        refused(
            "Scalar(\"speed\", 2.8)",
            "Scalar(\"aim\", 2.8)",
            "rules[0].then[1]",
        );
        refused(
            "Scalar(\"speed\", 2.8)",
            "Scalar(\"pace\", 2.8)",
            "rules[0].then[1]",
        );
        refused(
            "Term(\"aim\", \"up\")",
            "Term(\"aim\", \"down\")",
            "rules[1].then[2]",
        );
        refused(
            "Term(\"aim\", \"up\")",
            "Term(\"speed\", \"up\")",
            "rules[1].then[2]",
        );
    }

    #[test]
    fn a_vote_needs_an_output_that_takes_it() {
        refused(
            "(name: \"goal\", target: GoalMode, defuzz: WinnerTakeAll),",
            "",
            "rules[1].then[1]",
        );
    }

    #[test]
    fn counts_and_depth_have_limits() {
        let base = CrowdBrainDef::from_ron(SAMPLE).expect("the sample loads");
        let path = |brain: &CrowdBrainDef| match brain.validate() {
            Err(AuthoredError::Invalid { path, .. }) => path,
            other => panic!("{other:?}"),
        };

        let var = |i: usize| BrainVarDef {
            name: format!("free_{i}"),
            default: 0.0,
            min: 0.0,
            max: 1.0,
        };
        let mut brain = base.clone();
        brain.vars.extend((0..11).map(var));
        assert_eq!(brain.validate(), Ok(()), "twelve free variables fit");
        brain.vars.push(var(11));
        assert_eq!(path(&brain), "vars (without the reserved names)");

        let mut brain = base.clone();
        brain.rules = vec![base.rules[1].clone(); MAX_BRAIN_RULES];
        assert_eq!(
            brain.validate().map_err(|e| e.to_string()),
            Ok(()),
            "128 rules fit"
        );
        brain.rules.push(base.rules[1].clone());
        assert_eq!(path(&brain), "rules");

        let nested = |depth: usize| {
            (1..depth).fold(FuzzyExpr::Term("threat".into(), "far".into()), |child, _| {
                FuzzyExpr::Not(Box::new(child))
            })
        };
        let mut brain = base.clone();
        brain.rules[0].when = nested(MAX_EXPR_DEPTH);
        assert_eq!(brain.validate(), Ok(()));
        brain.rules[0].when = nested(MAX_EXPR_DEPTH + 1);
        assert_eq!(path(&brain), "rules[0].when");
        brain.rules[0].when = FuzzyExpr::OrMax(vec![nested(1); MAX_EXPR_NODES]);
        assert_eq!(path(&brain), "rules[0].when");
        brain.rules[0].when = FuzzyExpr::OrMax(vec![nested(1); MAX_EXPR_NODES - 1]);
        assert_eq!(brain.validate(), Ok(()));

        let mut brain = base;
        brain.rules[0].then = vec![RuleConsequent::Scalar("speed".into(), 1.0); MAX_RULE_CONSEQUENTS + 1];
        assert_eq!(path(&brain), "rules[0].then");
    }

    #[test]
    fn hostile_nesting_is_an_error_and_not_a_crash() {
        let deep = format!(
            "{}{}{}",
            "Not(".repeat(100_000),
            "Term(\"a\", \"b\")",
            ")".repeat(100_000)
        );
        let error = load("Term(\"threat\", \"near\")", &deep).expect_err("too deep");
        assert_eq!(error.code(), "crowd_brain_parse");
    }
}
