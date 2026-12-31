// SPDX-License-Identifier: MPL-2.0
//! The Utility AI editor: one panel over both utility formats, the ECS reasoner's
//! `.utility.ron` (`regia_ai::UtilityAiDef`) and the lockstep catalogue's `.detutility.ron`
//! (`regia_ai::det::DetUtilityFile`).
//!
//! The panel lists the options (actions), each option's considerations (input, curve kind and
//! parameters, weight, multiplier flag), plots every consideration's response curve sampled over
//! 0..1, shows the runtime's validation error inline, and saves the canonical text atomically. Every
//! document edit is a [`UtilityEdit`] snapshot on the editor's shared [`UndoStack`], so `editor.undo`
//! and Ctrl+Z revert it in order with level edits.
//!
//! The editor never scores or validates by itself: validation is `regia_ai::Reasoner::new` and
//! `regia_ai::det::UtilityCatalogue::from_file`, the plot and the preview call the runtime curves
//! (`ResponseCurve::evaluate` of either crate), and the live view copies what the running
//! `UtilityReasoner` decided (`last_report`) and would decide now (`explain`).
//!
//! An edit that would turn a valid document into an invalid one is refused (`invalid_asset`, with
//! the runtime's error code); a document that is already invalid (a file opened with an error)
//! takes any edit, so it can be repaired. Saving an invalid document is refused: the runtime would
//! not load it.
//!
//! While the game plays, the panel lists the play world's utility reasoners and shows the watched
//! one's last decision; saving a `.utility.ron` that a running reasoner uses hands the new definition
//! to the play world's `UtilityDefs`, so the agents pick it up on the next step with their state kept.
//! A `.detutility.ron` has no play-world reasoner here: its live section shows
//! `UtilityCatalogue::explain` for the typed inputs.
//! A `Piecewise` curve's points are edited on the panel through [`apply_piecewise_edit`] (add, move,
//! delete; an order that is not strictly increasing is refused and the document stays).
//! Agent surface: `editor.utility_*` ([`agent`], `book/agents/utility-editor.md`).

pub mod agent;
pub(crate) mod autosave;
pub mod panel;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use regia_ai::det::{
    ArgMaxIdx, ConsiderationFile, CurveFile, DET_UTILITY_FORMAT_VERSION, DET_UTILITY_SUFFIX, DecisionPolicy,
    DetUtilityError, DetUtilityFile, InputDef, OptionExplain, OptionFile, OptionIdx, UtilityCatalogue,
    score_options_idx,
};
use regia_ai::{
    ActionDef, Blackboard, ConsiderationDef, CurvePoint, DecisionReport, Reasoner, ResponseCurve,
    SelectionMode, UtilityAiDef, UtilityAiError, UtilityClock, UtilityDefs, UtilityReasoner,
};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::command::{EditorCommand, UndoStack};
use crate::pie::PieSession;

/// The ECS reasoner's file suffix.
pub const UTILITY_SUFFIX: &str = ".utility.ron";

/// The default number of curve samples a plot draws (and `editor.utility_state { samples }` returns).
pub const PLOT_SAMPLES: usize = 65;

/// The most curve samples one state request may ask for.
pub const MAX_PLOT_SAMPLES: usize = 1025;

/// Which utility format a document is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtilityKind {
    /// `.utility.ron`: the ECS reasoner (`regia_ai::UtilityAiDef`).
    Utility,
    /// `.detutility.ron`: the lockstep catalogue (`regia_ai::det::DetUtilityFile`).
    DetUtility,
}

impl UtilityKind {
    /// The kind of a path, by its suffix (`None`: neither suffix).
    #[must_use]
    pub fn of_path(path: &str) -> Option<Self> {
        let lower = path.to_ascii_lowercase();
        // `.detutility.ron` does not end with `.utility.ron` (the byte before `utility` is `t`), so
        // the order does not matter; the longer suffix is still checked first.
        if lower.ends_with(DET_UTILITY_SUFFIX) {
            Some(Self::DetUtility)
        } else if lower.ends_with(UTILITY_SUFFIX) {
            Some(Self::Utility)
        } else {
            None
        }
    }

    /// The file suffix.
    #[must_use]
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Utility => UTILITY_SUFFIX,
            Self::DetUtility => DET_UTILITY_SUFFIX,
        }
    }

    /// The wire name (`utility`, `det_utility`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Utility => "utility",
            Self::DetUtility => "det_utility",
        }
    }

    /// The kind with wire name `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "utility" => Some(Self::Utility),
            "det_utility" => Some(Self::DetUtility),
            _ => None,
        }
    }
}

/// An open document: one of the two formats.
#[derive(Debug, Clone, PartialEq)]
pub enum UtilityDoc {
    /// A `.utility.ron`.
    Utility(UtilityAiDef),
    /// A `.detutility.ron`.
    DetUtility(DetUtilityFile),
}

/// The problem that makes a document invalid: the runtime's first error, located.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UtilityIssue {
    /// The runtime's error code (`regia_ai::UtilityAiError::reason` or
    /// `regia_ai::det::DetUtilityError::code`).
    pub code: String,
    /// The runtime's message.
    pub message: String,
    /// The option (action) it is about, when the error names one.
    pub option: Option<usize>,
    /// The consideration it is about, when the error names one.
    pub consideration: Option<usize>,
}

impl UtilityDoc {
    /// The document's kind.
    #[must_use]
    pub fn kind(&self) -> UtilityKind {
        match self {
            Self::Utility(_) => UtilityKind::Utility,
            Self::DetUtility(_) => UtilityKind::DetUtility,
        }
    }

    /// A small valid starting document of `kind`: one option `idle` with one linear consideration on
    /// the input `need`.
    #[must_use]
    pub fn starter(kind: UtilityKind) -> Self {
        match kind {
            UtilityKind::Utility => Self::Utility(UtilityAiDef {
                actions: vec![ActionDef {
                    name: "idle".into(),
                    considerations: vec![new_consideration("need")],
                    weight: 1.0,
                    cooldown: 0.0,
                    momentum: 0.0,
                }],
                ..UtilityAiDef::default()
            }),
            UtilityKind::DetUtility => Self::DetUtility(DetUtilityFile {
                format_version: DET_UTILITY_FORMAT_VERSION,
                name: String::new(),
                inputs: vec![InputDef { name: "need".into() }],
                options: vec![OptionFile {
                    name: "idle".into(),
                    min_score: 0.0,
                    considerations: vec![new_det_consideration("need")],
                }],
            }),
        }
    }

    /// Parses `text` as `kind`. A file that parses but breaks a runtime rule opens (its issue is
    /// shown); text that is not the format, or a version this build does not read, does not.
    ///
    /// # Errors
    ///
    /// The runtime's parse or version error as `(code, message)`.
    pub fn parse(kind: UtilityKind, text: &str) -> Result<Self, (String, String)> {
        match kind {
            UtilityKind::Utility => UtilityAiDef::from_ron(text)
                .map(Self::Utility)
                .map_err(|e| (e.reason().to_string(), e.to_string())),
            UtilityKind::DetUtility => match UtilityCatalogue::from_ron_str(text) {
                Ok(catalogue) => Ok(Self::DetUtility(catalogue.to_file())),
                Err(e) => {
                    // Not the format, a version this build does not read, or an oversized text: no
                    // document. A rule the parsed file breaks: open it with the issue shown.
                    let fatal = matches!(
                        e,
                        DetUtilityError::Parse { .. }
                            | DetUtilityError::NewerVersion { .. }
                            | DetUtilityError::UnsupportedVersion { .. }
                            | DetUtilityError::TextTooLarge { .. }
                    );
                    if fatal {
                        return Err((e.code().to_string(), e.to_string()));
                    }
                    ron::from_str::<DetUtilityFile>(text)
                        .map(Self::DetUtility)
                        .map_err(|_| (e.code().to_string(), e.to_string()))
                }
            },
        }
    }

    /// The runtime's verdict: `None` when the runtime builds it, else its first error.
    #[must_use]
    pub fn issue(&self) -> Option<UtilityIssue> {
        match self {
            Self::Utility(def) => Reasoner::new(def).err().map(|e| ecs_issue(def, &e)),
            Self::DetUtility(file) => UtilityCatalogue::from_file(file).err().map(|e| {
                let (option, consideration) = det_location(file, &e);
                UtilityIssue {
                    code: e.code().to_string(),
                    message: e.to_string(),
                    option,
                    consideration,
                }
            }),
        }
    }

    /// The format's text without the runtime check (what autosave keeps while the document is
    /// invalid): the same serializer the save uses.
    ///
    /// # Errors
    ///
    /// The serializer failed.
    pub fn to_text_unchecked(&self) -> Result<String, String> {
        match self {
            Self::Utility(def) => def.to_ron().map_err(|e| e.to_string()),
            Self::DetUtility(file) => {
                ron::ser::to_string_pretty(file, regia_core::ron_pretty()).map_err(|e| e.to_string())
            }
        }
    }

    /// The canonical text the editor saves (the runtime's own writer).
    ///
    /// # Errors
    ///
    /// The document is invalid (`(code, message)` of its issue), or the writer failed.
    pub fn to_canonical(&self) -> Result<String, (String, String)> {
        if let Some(issue) = self.issue() {
            return Err((issue.code, issue.message));
        }
        match self {
            Self::Utility(def) => def.to_ron().map_err(|e| (e.reason().to_string(), e.to_string())),
            // `UtilityCatalogue::to_ron` sets `new_line("\n")` (the same line ending as
            // `regia_core::ron_pretty` for this shape). The editor saves that text unchanged, so a
            // Windows host and a Unix host write the same bytes. Unknown fields never reach the
            // writer: the file types refuse them at parse.
            Self::DetUtility(file) => UtilityCatalogue::from_file(file)
                .map(|c| c.to_ron())
                .map_err(|e| (e.code().to_string(), e.to_string())),
        }
    }

    /// How many options (actions) the document declares.
    #[must_use]
    pub fn option_count(&self) -> usize {
        match self {
            Self::Utility(def) => def.actions.len(),
            Self::DetUtility(file) => file.options.len(),
        }
    }

    /// The name of option `index`.
    #[must_use]
    pub fn option_name(&self, index: usize) -> Option<&str> {
        match self {
            Self::Utility(def) => def.actions.get(index).map(|a| a.name.as_str()),
            Self::DetUtility(file) => file.options.get(index).map(|o| o.name.as_str()),
        }
    }

    /// How many considerations option `index` has (0 for no such option).
    #[must_use]
    pub fn consideration_count(&self, index: usize) -> usize {
        match self {
            Self::Utility(def) => def.actions.get(index).map_or(0, |a| a.considerations.len()),
            Self::DetUtility(file) => file.options.get(index).map_or(0, |o| o.considerations.len()),
        }
    }

    /// The curve of consideration `consideration` of option `option`.
    #[must_use]
    pub fn curve(&self, option: usize, consideration: usize) -> Option<CurveRef<'_>> {
        match self {
            Self::Utility(def) => def
                .actions
                .get(option)
                .and_then(|a| a.considerations.get(consideration))
                .map(|c| CurveRef::Utility(&c.curve)),
            Self::DetUtility(file) => file
                .options
                .get(option)
                .and_then(|o| o.considerations.get(consideration))
                .map(|c| CurveRef::DetUtility(c.curve)),
        }
    }
}

/// A consideration reading `key` over 0..1 with the identity curve.
fn new_consideration(key: &str) -> ConsiderationDef {
    ConsiderationDef {
        key: key.to_string(),
        min: 0.0,
        max: 1.0,
        curve: ResponseCurve::default(),
    }
}

/// An additive consideration on `input` with a linear curve of slope 1.
fn new_det_consideration(input: &str) -> ConsiderationFile {
    ConsiderationFile {
        input: input.to_string(),
        curve: CurveFile {
            kind: regia_ai::det::CurveKind::Linear,
            m: 1.0,
            k: 0.0,
            b: 0.0,
            c: 0.0,
        },
        weight: 1.0,
        multiplier: false,
    }
}

fn ecs_issue(def: &UtilityAiDef, error: &UtilityAiError) -> UtilityIssue {
    let (action, key) = match error {
        UtilityAiError::DuplicateName(name) => {
            // The second declaration is the one in the way.
            let option = def
                .actions
                .iter()
                .enumerate()
                .filter(|(_, a)| &a.name == name)
                .nth(1)
                .map(|(i, _)| i);
            return UtilityIssue {
                code: error.reason().to_string(),
                message: error.to_string(),
                option,
                consideration: None,
            };
        }
        UtilityAiError::EmptyName => {
            let option = def.actions.iter().position(|a| a.name.is_empty());
            return UtilityIssue {
                code: error.reason().to_string(),
                message: error.to_string(),
                option,
                consideration: None,
            };
        }
        UtilityAiError::BadValue(action) => (Some(action.as_str()), None),
        UtilityAiError::TooManyConsiderations { action, .. } => (Some(action.as_str()), None),
        UtilityAiError::BadRange { action, key } | UtilityAiError::BadCurve { action, key } => {
            (Some(action.as_str()), Some(key.as_str()))
        }
        _ => (None, None),
    };
    let option = action.and_then(|name| def.actions.iter().position(|a| a.name == name));
    let consideration = match (option, key) {
        (Some(o), Some(key)) => def.actions[o].considerations.iter().position(|c| c.key == key),
        // A bad value with an empty key points at that consideration.
        (Some(o), None) => def.actions[o]
            .considerations
            .iter()
            .position(|c| c.key.is_empty() || !c.min.is_finite() || !c.max.is_finite()),
        _ => None,
    };
    UtilityIssue {
        code: error.reason().to_string(),
        message: error.to_string(),
        option,
        consideration,
    }
}

fn det_location(
    file: &DetUtilityFile,
    error: &regia_ai::det::DetUtilityError,
) -> (Option<usize>, Option<usize>) {
    use regia_ai::det::DetUtilityError as E;
    let by_name = |name: &str| file.options.iter().position(|o| o.name == name);
    match error {
        E::UnknownInput { option, input } => {
            let o = by_name(option);
            let c = o.and_then(|o| {
                file.options[o]
                    .considerations
                    .iter()
                    .position(|c| &c.input == input)
            });
            (o, c)
        }
        E::NonFinite { option, field } => {
            let o = by_name(option);
            // `considerations[i].…`
            let c = field
                .strip_prefix("considerations[")
                .and_then(|rest| rest.split(']').next())
                .and_then(|i| i.parse::<usize>().ok());
            (o, c)
        }
        E::DuplicateName { kind: "option", name } => (
            file.options
                .iter()
                .enumerate()
                .filter(|(_, o)| &o.name == name)
                .nth(1)
                .map(|(i, _)| i),
            None,
        ),
        E::BadName { kind: "option", name } => (by_name(name), None),
        _ => (None, None),
    }
}

/// A consideration's curve, of either format.
#[derive(Debug, Clone, Copy)]
pub enum CurveRef<'a> {
    /// A `.utility.ron` curve.
    Utility(&'a ResponseCurve),
    /// A `.detutility.ron` curve.
    DetUtility(CurveFile),
}

impl CurveRef<'_> {
    /// The runtime's value at `x`: `regia_ai::ResponseCurve::evaluate` or
    /// `regia_ai::det::ResponseCurve::evaluate`.
    #[must_use]
    pub fn evaluate(&self, x: f32) -> f32 {
        match self {
            Self::Utility(curve) => curve.evaluate(x),
            Self::DetUtility(curve) => regia_ai::det::ResponseCurve::from(*curve).evaluate(x),
        }
    }

    /// The kind's name as the file spells it (`Logistic`).
    #[must_use]
    pub fn kind_name(&self) -> String {
        let value = match self {
            Self::Utility(curve) => serde_json::to_value(curve.kind),
            Self::DetUtility(curve) => serde_json::to_value(curve.kind),
        };
        value
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }
}

/// The x of sample `i` of `n` over 0..1 (`n >= 2`; the ends are exactly 0 and 1).
#[must_use]
pub fn sample_x(i: usize, n: usize) -> f32 {
    if n < 2 {
        return 0.0;
    }
    i as f32 / (n - 1) as f32
}

/// The curve sampled at `n` evenly spaced x over 0..1 (at least two samples), each `[x, y]` with `y`
/// the runtime curve's value: what the plot draws and `editor.utility_state { samples }` returns.
#[must_use]
pub fn curve_samples(curve: CurveRef<'_>, n: usize) -> Vec<[f32; 2]> {
    let n = n.clamp(2, MAX_PLOT_SAMPLES);
    (0..n)
        .map(|i| {
            let x = sample_x(i, n);
            [x, curve.evaluate(x)]
        })
        .collect()
}

/// The `.utility.ron` curve kinds, in menu order.
pub const UTILITY_CURVE_KINDS: [&str; 6] = ["Linear", "Quadratic", "Logistic", "Logit", "Step", "Piecewise"];

/// The `.detutility.ron` curve kinds, in menu order.
pub const DET_CURVE_KINDS: [&str; 7] = [
    "Linear",
    "Quadratic",
    "InverseQuadratic",
    "Logistic",
    "InverseLogistic",
    "Plateau",
    "Band",
];

/// One edit operation (`editor.utility_edit { ops }`, the panel's edits). Indices are positions in
/// the document (`editor.utility_state` lists them). Fields a kind does not have are `bad_op`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum UtilityOp {
    /// Adds an option (action) with no considerations, at `index` (default: the end). `name`
    /// defaults to the first free `option_<n>`.
    AddOption {
        /// The new option's name.
        #[serde(default)]
        name: Option<String>,
        /// Where it goes.
        #[serde(default)]
        index: Option<usize>,
    },
    /// Removes option `option`.
    RemoveOption {
        /// The option.
        option: usize,
    },
    /// Moves option `option` to position `to` (the tie order of both formats).
    MoveOption {
        /// The option.
        option: usize,
        /// Its new position.
        to: usize,
    },
    /// Sets option fields. `weight`, `cooldown` and `momentum` are `.utility.ron` fields; `min_score`
    /// is a `.detutility.ron` field.
    SetOption {
        /// The option.
        option: usize,
        /// New name.
        #[serde(default)]
        name: Option<String>,
        /// Action weight (`.utility.ron`).
        #[serde(default)]
        weight: Option<f32>,
        /// Cooldown seconds (`.utility.ron`).
        #[serde(default)]
        cooldown: Option<f32>,
        /// Momentum bonus (`.utility.ron`).
        #[serde(default)]
        momentum: Option<f32>,
        /// Floor (`.detutility.ron`).
        #[serde(default)]
        min_score: Option<f32>,
    },
    /// Adds a consideration to option `option` at `index` (default: the end) reading `input` (the
    /// blackboard key, or the catalogue input; default `need` for `.utility.ron`, the first input
    /// for `.detutility.ron`) with an identity-like curve.
    AddConsideration {
        /// The option.
        option: usize,
        /// The key or input.
        #[serde(default)]
        input: Option<String>,
        /// Where it goes.
        #[serde(default)]
        index: Option<usize>,
    },
    /// Removes a consideration.
    RemoveConsideration {
        /// The option.
        option: usize,
        /// The consideration.
        consideration: usize,
    },
    /// Moves a consideration within its option.
    MoveConsideration {
        /// The option.
        option: usize,
        /// The consideration.
        consideration: usize,
        /// Its new position.
        to: usize,
    },
    /// Sets consideration fields. `min` and `max` (the normalisation range) are `.utility.ron`
    /// fields; `weight` and `multiplier` are `.detutility.ron` fields.
    SetConsideration {
        /// The option.
        option: usize,
        /// The consideration.
        consideration: usize,
        /// Blackboard key or catalogue input.
        #[serde(default)]
        input: Option<String>,
        /// Input value that normalises to 0 (`.utility.ron`).
        #[serde(default)]
        min: Option<f32>,
        /// Input value that normalises to 1 (`.utility.ron`).
        #[serde(default)]
        max: Option<f32>,
        /// Additive weight (`.detutility.ron`).
        #[serde(default)]
        weight: Option<f32>,
        /// Multiply in instead of adding (`.detutility.ron`).
        #[serde(default)]
        multiplier: Option<bool>,
    },
    /// Sets a consideration's curve. `kind` is a kind name of the document's format
    /// ([`UTILITY_CURVE_KINDS`], [`DET_CURVE_KINDS`]); `slope`, `exponent`, `x_shift`, `y_shift`
    /// and `points` are `.utility.ron` parameters, `m`, `k`, `b` and `c` `.detutility.ron` ones.
    SetCurve {
        /// The option.
        option: usize,
        /// The consideration.
        consideration: usize,
        /// The curve family.
        #[serde(default)]
        kind: Option<String>,
        /// `.utility.ron` slope.
        #[serde(default)]
        slope: Option<f32>,
        /// `.utility.ron` exponent.
        #[serde(default)]
        exponent: Option<f32>,
        /// `.utility.ron` x shift.
        #[serde(default)]
        x_shift: Option<f32>,
        /// `.utility.ron` y shift.
        #[serde(default)]
        y_shift: Option<f32>,
        /// `.utility.ron` piecewise points, `[[x, y], ...]`.
        #[serde(default)]
        points: Option<Vec<[f32; 2]>>,
        /// `.detutility.ron` slope or sharpness.
        #[serde(default)]
        m: Option<f32>,
        /// `.detutility.ron` knee.
        #[serde(default)]
        k: Option<f32>,
        /// `.detutility.ron` band center.
        #[serde(default)]
        b: Option<f32>,
        /// `.detutility.ron` band half-width.
        #[serde(default)]
        c: Option<f32>,
    },
    /// Sets the selection mode (`.utility.ron`): `best`, or `weighted_random` with `top_n` (default
    /// 3) and `margin` (default 0.2).
    SetSelection {
        /// `best` or `weighted_random`.
        mode: String,
        /// Candidates in the draw.
        #[serde(default)]
        top_n: Option<usize>,
        /// Score window below the best.
        #[serde(default)]
        margin: Option<f32>,
    },
    /// Sets the weighted-random seed (`.utility.ron`).
    SetSeed {
        /// The seed.
        seed: u64,
    },
    /// Sets the free text: the `.utility.ron` description, the `.detutility.ron` name.
    SetDescription {
        /// The text.
        text: String,
    },
    /// Adds a catalogue input at the end (`.detutility.ron`).
    AddInput {
        /// Its name.
        name: String,
    },
    /// Removes a catalogue input (`.detutility.ron`). A consideration still reading it makes the
    /// catalogue invalid.
    RemoveInput {
        /// Its name.
        name: String,
    },
    /// Renames a catalogue input and every consideration reading it (`.detutility.ron`).
    RenameInput {
        /// Its name.
        name: String,
        /// The new name.
        to: String,
    },
}

/// Why an edit batch was refused. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UtilityEditError {
    /// `bad_op` (the op does not fit the document) or `invalid_asset` (the batch would make a
    /// valid document invalid).
    pub reason: &'static str,
    /// The op at fault (`None` for `invalid_asset`: the batch as a whole).
    pub op_index: Option<usize>,
    /// The runtime's error code, for `invalid_asset`.
    pub code: Option<String>,
    /// What went wrong.
    pub message: String,
}

fn bad_op(i: usize, message: impl Into<String>) -> UtilityEditError {
    UtilityEditError {
        reason: "bad_op",
        op_index: Some(i),
        code: None,
        message: message.into(),
    }
}

fn index_of<T>(list: &[T], index: usize, what: &str, i: usize) -> Result<usize, UtilityEditError> {
    if index < list.len() {
        Ok(index)
    } else {
        Err(bad_op(
            i,
            format!("{what} {index} does not exist ({} declared)", list.len()),
        ))
    }
}

fn only(kind: UtilityKind, wanted: UtilityKind, field: &str, i: usize) -> Result<(), UtilityEditError> {
    if kind == wanted {
        Ok(())
    } else {
        Err(bad_op(i, format!("`{field}` is a {} field", wanted.suffix())))
    }
}

fn free_name(taken: &[&str]) -> String {
    (1..)
        .map(|n| format!("option_{n}"))
        .find(|name| !taken.contains(&name.as_str()))
        .unwrap_or_default()
}

fn parse_kind<K: serde::de::DeserializeOwned>(
    kind: &str,
    i: usize,
    valid: &[&str],
) -> Result<K, UtilityEditError> {
    serde_json::from_value::<K>(serde_json::Value::String(kind.to_string())).map_err(|_| {
        bad_op(
            i,
            format!("unknown curve kind `{kind}`; one of {}", valid.join(", ")),
        )
    })
}

fn move_item<T>(list: &mut Vec<T>, from: usize, to: usize, i: usize) -> Result<(), UtilityEditError> {
    let from = index_of(list, from, "entry", i)?;
    if to >= list.len() {
        return Err(bad_op(
            i,
            format!("position {to} is past the end ({} entries)", list.len()),
        ));
    }
    let item = list.remove(from);
    list.insert(to, item);
    Ok(())
}

/// Applies one op to `doc`.
fn apply_op(doc: &mut UtilityDoc, op: &UtilityOp, i: usize) -> Result<(), UtilityEditError> {
    let kind = doc.kind();
    match (doc, op) {
        (doc, UtilityOp::AddOption { name, index }) => {
            let taken: Vec<String> = (0..doc.option_count())
                .filter_map(|o| doc.option_name(o).map(str::to_string))
                .collect();
            let taken: Vec<&str> = taken.iter().map(String::as_str).collect();
            let name = name.clone().unwrap_or_else(|| free_name(&taken));
            let at = index.unwrap_or(doc.option_count());
            if at > doc.option_count() {
                return Err(bad_op(i, format!("position {at} is past the end")));
            }
            match doc {
                UtilityDoc::Utility(def) => def.actions.insert(
                    at,
                    ActionDef {
                        name,
                        considerations: Vec::new(),
                        weight: 1.0,
                        cooldown: 0.0,
                        momentum: 0.0,
                    },
                ),
                UtilityDoc::DetUtility(file) => file.options.insert(
                    at,
                    OptionFile {
                        name,
                        min_score: 0.0,
                        considerations: Vec::new(),
                    },
                ),
            }
        }
        (UtilityDoc::Utility(def), UtilityOp::RemoveOption { option }) => {
            let o = index_of(&def.actions, *option, "option", i)?;
            def.actions.remove(o);
        }
        (UtilityDoc::DetUtility(file), UtilityOp::RemoveOption { option }) => {
            let o = index_of(&file.options, *option, "option", i)?;
            file.options.remove(o);
        }
        (UtilityDoc::Utility(def), UtilityOp::MoveOption { option, to }) => {
            move_item(&mut def.actions, *option, *to, i)?
        }
        (UtilityDoc::DetUtility(file), UtilityOp::MoveOption { option, to }) => {
            move_item(&mut file.options, *option, *to, i)?;
        }
        (
            doc,
            UtilityOp::SetOption {
                option,
                name,
                weight,
                cooldown,
                momentum,
                min_score,
            },
        ) => {
            if weight.is_some() || cooldown.is_some() || momentum.is_some() {
                only(kind, UtilityKind::Utility, "weight/cooldown/momentum", i)?;
            }
            if min_score.is_some() {
                only(kind, UtilityKind::DetUtility, "min_score", i)?;
            }
            match doc {
                UtilityDoc::Utility(def) => {
                    let o = index_of(&def.actions, *option, "option", i)?;
                    let action = &mut def.actions[o];
                    if let Some(name) = name {
                        action.name.clone_from(name);
                    }
                    if let Some(v) = weight {
                        action.weight = *v;
                    }
                    if let Some(v) = cooldown {
                        action.cooldown = *v;
                    }
                    if let Some(v) = momentum {
                        action.momentum = *v;
                    }
                }
                UtilityDoc::DetUtility(file) => {
                    let o = index_of(&file.options, *option, "option", i)?;
                    let entry = &mut file.options[o];
                    if let Some(name) = name {
                        entry.name.clone_from(name);
                    }
                    if let Some(v) = min_score {
                        entry.min_score = *v;
                    }
                }
            }
        }
        (UtilityDoc::Utility(def), UtilityOp::AddConsideration { option, input, index }) => {
            let o = index_of(&def.actions, *option, "option", i)?;
            let list = &mut def.actions[o].considerations;
            let at = index.unwrap_or(list.len());
            if at > list.len() {
                return Err(bad_op(i, format!("position {at} is past the end")));
            }
            list.insert(at, new_consideration(input.as_deref().unwrap_or("need")));
        }
        (UtilityDoc::DetUtility(file), UtilityOp::AddConsideration { option, input, index }) => {
            let o = index_of(&file.options, *option, "option", i)?;
            let input = match input {
                Some(input) => input.clone(),
                None => file
                    .inputs
                    .first()
                    .map(|d| d.name.clone())
                    .ok_or_else(|| bad_op(i, "the catalogue has no inputs: add one first (add_input)"))?,
            };
            let list = &mut file.options[o].considerations;
            let at = index.unwrap_or(list.len());
            if at > list.len() {
                return Err(bad_op(i, format!("position {at} is past the end")));
            }
            list.insert(at, new_det_consideration(&input));
        }
        (
            UtilityDoc::Utility(def),
            UtilityOp::RemoveConsideration {
                option,
                consideration,
            },
        ) => {
            let o = index_of(&def.actions, *option, "option", i)?;
            let c = index_of(&def.actions[o].considerations, *consideration, "consideration", i)?;
            def.actions[o].considerations.remove(c);
        }
        (
            UtilityDoc::DetUtility(file),
            UtilityOp::RemoveConsideration {
                option,
                consideration,
            },
        ) => {
            let o = index_of(&file.options, *option, "option", i)?;
            let c = index_of(
                &file.options[o].considerations,
                *consideration,
                "consideration",
                i,
            )?;
            file.options[o].considerations.remove(c);
        }
        (
            UtilityDoc::Utility(def),
            UtilityOp::MoveConsideration {
                option,
                consideration,
                to,
            },
        ) => {
            let o = index_of(&def.actions, *option, "option", i)?;
            move_item(&mut def.actions[o].considerations, *consideration, *to, i)?;
        }
        (
            UtilityDoc::DetUtility(file),
            UtilityOp::MoveConsideration {
                option,
                consideration,
                to,
            },
        ) => {
            let o = index_of(&file.options, *option, "option", i)?;
            move_item(&mut file.options[o].considerations, *consideration, *to, i)?;
        }
        (
            doc,
            UtilityOp::SetConsideration {
                option,
                consideration,
                input,
                min,
                max,
                weight,
                multiplier,
            },
        ) => {
            if min.is_some() || max.is_some() {
                only(kind, UtilityKind::Utility, "min/max", i)?;
            }
            if weight.is_some() || multiplier.is_some() {
                only(kind, UtilityKind::DetUtility, "weight/multiplier", i)?;
            }
            match doc {
                UtilityDoc::Utility(def) => {
                    let o = index_of(&def.actions, *option, "option", i)?;
                    let c = index_of(&def.actions[o].considerations, *consideration, "consideration", i)?;
                    let entry = &mut def.actions[o].considerations[c];
                    if let Some(key) = input {
                        entry.key.clone_from(key);
                    }
                    if let Some(v) = min {
                        entry.min = *v;
                    }
                    if let Some(v) = max {
                        entry.max = *v;
                    }
                }
                UtilityDoc::DetUtility(file) => {
                    let o = index_of(&file.options, *option, "option", i)?;
                    let c = index_of(
                        &file.options[o].considerations,
                        *consideration,
                        "consideration",
                        i,
                    )?;
                    let entry = &mut file.options[o].considerations[c];
                    if let Some(name) = input {
                        entry.input.clone_from(name);
                    }
                    if let Some(v) = weight {
                        entry.weight = *v;
                    }
                    if let Some(v) = multiplier {
                        entry.multiplier = *v;
                    }
                }
            }
        }
        (
            doc,
            UtilityOp::SetCurve {
                option,
                consideration,
                kind: curve_kind,
                slope,
                exponent,
                x_shift,
                y_shift,
                points,
                m,
                k,
                b,
                c,
            },
        ) => {
            if slope.is_some()
                || exponent.is_some()
                || x_shift.is_some()
                || y_shift.is_some()
                || points.is_some()
            {
                only(
                    kind,
                    UtilityKind::Utility,
                    "slope/exponent/x_shift/y_shift/points",
                    i,
                )?;
            }
            if m.is_some() || k.is_some() || b.is_some() || c.is_some() {
                only(kind, UtilityKind::DetUtility, "m/k/b/c", i)?;
            }
            match doc {
                UtilityDoc::Utility(def) => {
                    let o = index_of(&def.actions, *option, "option", i)?;
                    let ci = index_of(&def.actions[o].considerations, *consideration, "consideration", i)?;
                    let curve = &mut def.actions[o].considerations[ci].curve;
                    if let Some(name) = curve_kind {
                        curve.kind = parse_kind(name, i, &UTILITY_CURVE_KINDS)?;
                    }
                    if let Some(v) = slope {
                        curve.slope = *v;
                    }
                    if let Some(v) = exponent {
                        curve.exponent = *v;
                    }
                    if let Some(v) = x_shift {
                        curve.x_shift = *v;
                    }
                    if let Some(v) = y_shift {
                        curve.y_shift = *v;
                    }
                    if let Some(list) = points {
                        curve.points = list.iter().map(|[x, y]| CurvePoint { x: *x, y: *y }).collect();
                    }
                }
                UtilityDoc::DetUtility(file) => {
                    let o = index_of(&file.options, *option, "option", i)?;
                    let ci = index_of(
                        &file.options[o].considerations,
                        *consideration,
                        "consideration",
                        i,
                    )?;
                    let curve = &mut file.options[o].considerations[ci].curve;
                    if let Some(name) = curve_kind {
                        curve.kind = parse_kind(name, i, &DET_CURVE_KINDS)?;
                    }
                    if let Some(v) = m {
                        curve.m = *v;
                    }
                    if let Some(v) = k {
                        curve.k = *v;
                    }
                    if let Some(v) = b {
                        curve.b = *v;
                    }
                    if let Some(v) = c {
                        curve.c = *v;
                    }
                }
            }
        }
        (UtilityDoc::Utility(def), UtilityOp::SetSelection { mode, top_n, margin }) => {
            def.selection = match mode.as_str() {
                "best" => SelectionMode::Best,
                "weighted_random" => SelectionMode::WeightedRandom {
                    top_n: top_n.unwrap_or(3),
                    margin: margin.unwrap_or(0.2),
                },
                other => {
                    return Err(bad_op(
                        i,
                        format!("unknown selection mode `{other}`: best or weighted_random"),
                    ));
                }
            };
        }
        (UtilityDoc::Utility(def), UtilityOp::SetSeed { seed }) => def.seed = *seed,
        (UtilityDoc::Utility(def), UtilityOp::SetDescription { text }) => def.description.clone_from(text),
        (UtilityDoc::DetUtility(file), UtilityOp::SetDescription { text }) => file.name.clone_from(text),
        (UtilityDoc::DetUtility(file), UtilityOp::AddInput { name }) => {
            file.inputs.push(InputDef { name: name.clone() });
        }
        (UtilityDoc::DetUtility(file), UtilityOp::RemoveInput { name }) => {
            let at = file
                .inputs
                .iter()
                .position(|d| &d.name == name)
                .ok_or_else(|| bad_op(i, format!("no input `{name}`")))?;
            file.inputs.remove(at);
        }
        (UtilityDoc::DetUtility(file), UtilityOp::RenameInput { name, to }) => {
            let at = file
                .inputs
                .iter()
                .position(|d| &d.name == name)
                .ok_or_else(|| bad_op(i, format!("no input `{name}`")))?;
            file.inputs[at].name.clone_from(to);
            for option in &mut file.options {
                for c in &mut option.considerations {
                    if &c.input == name {
                        c.input.clone_from(to);
                    }
                }
            }
        }
        (UtilityDoc::DetUtility(_), UtilityOp::SetSelection { .. } | UtilityOp::SetSeed { .. }) => {
            return Err(bad_op(i, "selection and seed are .utility.ron fields"));
        }
        (
            UtilityDoc::Utility(_),
            UtilityOp::AddInput { .. } | UtilityOp::RemoveInput { .. } | UtilityOp::RenameInput { .. },
        ) => {
            return Err(bad_op(
                i,
                "inputs are a .detutility.ron list; a .utility.ron consideration names its blackboard key",
            ));
        }
    }
    Ok(())
}

/// Applies `ops` in order to a copy of `doc` (all or nothing), then checks the result: a batch that
/// makes a valid document invalid is refused with `invalid_asset`.
///
/// # Errors
///
/// The first op that does not fit (`bad_op`), or the runtime's error for the result
/// (`invalid_asset`).
pub fn apply_ops(doc: &UtilityDoc, ops: &[UtilityOp]) -> Result<UtilityDoc, UtilityEditError> {
    let mut after = doc.clone();
    for (i, op) in ops.iter().enumerate() {
        apply_op(&mut after, op, i)?;
    }
    if doc.issue().is_none()
        && let Some(issue) = after.issue()
    {
        return Err(UtilityEditError {
            reason: "invalid_asset",
            op_index: None,
            code: Some(issue.code),
            message: issue.message,
        });
    }
    Ok(after)
}

/// What the running reasoner the panel watches decided (while the game plays).
#[derive(Debug, Clone, PartialEq)]
pub struct LiveView {
    /// The reasoner's entity (bits) in the play world.
    pub entity: u64,
    /// Its `.utility.ron` path under `assets/` (empty: built in code).
    pub path: String,
    /// Its current action.
    pub current_action: String,
    /// Decisions it has taken.
    pub decisions: u64,
    /// The utility clock's step when this view was taken.
    pub tick: u64,
    /// The clock's `now`.
    pub now: f32,
    /// The running definition equals the open document.
    pub matches_document: bool,
    /// The report of its last decision (what `ai.utility_explain` answers as `last_decision`).
    pub last_decision: Option<DecisionReport>,
    /// What it would pick now (what `ai.utility_explain` answers as `explain`).
    pub explain: Option<DecisionReport>,
}

/// The utility editor's world resource: the open document, its undo session, the live view.
#[derive(Resource, Default)]
pub struct UtilityEditor {
    /// The file the document saves to (`None` for a new document not saved yet).
    pub path: Option<PathBuf>,
    /// The open document (`None`: nothing open).
    pub doc: Option<UtilityDoc>,
    /// The document as last opened or saved (`None`: never saved).
    saved: Option<UtilityDoc>,
    /// Bumped by every document change.
    pub revision: u64,
    /// Which document is open: undo entries of another document do nothing.
    session: u64,
    /// Last action's status line.
    pub toast: String,
    /// The selected option.
    pub selected: Option<usize>,
    /// Reasoners in the play world (entity bits), refreshed by [`pump`].
    pub agents: Vec<u64>,
    /// The reasoner to watch (entity bits). `None`: the first one running the open file.
    pub watch: Option<u64>,
    /// The watched reasoner's decision while the game plays.
    pub live: Option<LiveView>,
    /// A saved (or, by undo, restored) `.utility.ron` definition waiting to reach the play world's
    /// `UtilityDefs` ([`pump`]).
    push_pending: Option<UtilityAiDef>,
    /// Reasoner paths the last push updated.
    pub pushed: Vec<String>,
    /// Panel state (text fields, preview inputs, discard warning).
    pub ui: panel::PanelState,
    /// The bytes the document was read from or last written as (the conflict check's base,
    /// ADR-8691). `None` for a document that never had a file.
    disk: Option<crate::atomic_write::DiskBase>,
    /// Fields of the opened `.utility.ron` the format does not know (`actions[0].weigth`): a save
    /// that rewrites the file would drop them, so it is refused until they are fixed or dropped.
    unknown_fields: Vec<String>,
    /// The file changed on disk while the document had unsaved edits (or a save was refused for
    /// it): the panel shows Reload / Keep mine / Save as.
    disk_conflict: bool,
}

/// How [`save_document`] treats a changed file and unknown fields (ADR-8691).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveOptions {
    /// Keep mine: write even though the file changed on disk since it was opened or saved.
    pub overwrite: bool,
    /// Rewrite a `.utility.ron` whose opened text had fields the format does not know (they are
    /// dropped from the file).
    pub drop_unknown_fields: bool,
}

/// What one successful save did, for the undo step.
struct SaveRecord {
    path: PathBuf,
    wrote: bool,
    replaced: Option<Vec<u8>>,
    written: Vec<u8>,
    before_saved: Option<UtilityDoc>,
    before_disk: Option<crate::atomic_write::DiskBase>,
    before_path: Option<PathBuf>,
    after_saved: UtilityDoc,
}

impl UtilityEditor {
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
        let untouched_starter = self.saved.is_none()
            && self
                .doc
                .as_ref()
                .is_some_and(|doc| *doc == UtilityDoc::starter(doc.kind()));
        self.dirty() && !untouched_starter
    }

    /// Starts a new document of `kind` (the starter content), saved to `path` later.
    pub fn new_document(&mut self, kind: UtilityKind, path: Option<PathBuf>) {
        self.doc = Some(UtilityDoc::starter(kind));
        self.path = path;
        self.saved = None;
        self.disk = None;
        self.unknown_fields.clear();
        self.disk_conflict = false;
        self.session += 1;
        self.revision += 1;
        self.selected = Some(0);
        self.toast = format!("new {} document", kind.suffix());
    }

    /// Opens a `.utility.ron` or `.detutility.ron` (the kind comes from the suffix).
    ///
    /// # Errors
    ///
    /// Not one of the two suffixes, unreadable, or text the runtime cannot parse: `(code, message)`.
    pub fn open(&mut self, path: &Path) -> Result<(), (String, String)> {
        let kind = UtilityKind::of_path(&path.to_string_lossy()).ok_or_else(|| {
            (
                "bad_path".to_string(),
                format!("{} is not a utility file", path.display()),
            )
        })?;
        let bytes = regia_agent::confined_fs::read(path).map_err(|e| {
            (
                "open_failed".to_string(),
                format!("cannot read {}: {e}", path.display()),
            )
        })?;
        let text = std::str::from_utf8(&bytes).map_err(|e| {
            (
                "open_failed".to_string(),
                format!("{} is not UTF-8 text: {e}", path.display()),
            )
        })?;
        let doc = UtilityDoc::parse(kind, text)?;
        self.unknown_fields = match &doc {
            UtilityDoc::Utility(def) => unknown_utility_fields(text, def),
            // The catalogue parser refuses unknown fields itself (`det_utility_parse`).
            UtilityDoc::DetUtility(_) => Vec::new(),
        };
        self.disk = Some(crate::atomic_write::DiskBase::new(path, bytes));
        self.disk_conflict = false;
        self.saved = Some(doc.clone());
        self.doc = Some(doc);
        self.path = Some(path.to_path_buf());
        self.session += 1;
        self.revision += 1;
        self.selected = self
            .doc
            .as_ref()
            .is_some_and(|d| d.option_count() > 0)
            .then_some(0);
        self.toast = format!("opened {}", path.display());
        Ok(())
    }

    /// Puts a recovered document in the editor at `path` (unsaved: it differs from the file).
    pub fn recover(&mut self, doc: UtilityDoc, path: Option<PathBuf>, label: &str) {
        self.selected = (doc.option_count() > 0).then_some(0);
        self.doc = Some(doc);
        self.saved = None;
        // The conflict base is the file as it is now: the recovered text replaces it only on
        // an explicit Save, which then checks against these bytes.
        self.disk = path
            .as_deref()
            .and_then(|p| crate::atomic_write::DiskBase::read(p).ok());
        self.unknown_fields.clear();
        self.disk_conflict = false;
        self.path = path;
        self.session += 1;
        self.revision += 1;
        self.toast = format!("recovered {label}");
    }

    /// Fields of the opened `.utility.ron` the format does not know (`actions[0].weigth`). A save
    /// that rewrites the file refuses while there are any (`unknown_field`), unless
    /// [`SaveOptions::drop_unknown_fields`].
    #[must_use]
    pub fn unknown_fields(&self) -> &[String] {
        &self.unknown_fields
    }

    /// Whether the file now differs from the bytes the document was read from or last written as
    /// (reads the file). `false` for a document with no file.
    #[must_use]
    pub fn disk_changed(&self) -> bool {
        self.disk
            .as_ref()
            .is_some_and(crate::atomic_write::DiskBase::changed_on_disk)
    }

    /// Whether the panel shows the changed-on-disk prompt (Reload / Keep mine / Save as): the
    /// watcher saw the file change while the document had unsaved edits, or a save was refused
    /// with `disk_changed`.
    #[must_use]
    pub fn disk_conflict(&self) -> bool {
        self.disk_conflict
    }

    /// Re-reads the open file, discarding the document's unsaved edits (the prompt's Reload). The
    /// selection stays when the option still exists.
    ///
    /// # Errors
    ///
    /// No document path, or the [`open`](Self::open) errors.
    pub fn reload(&mut self) -> Result<(), (String, String)> {
        let path = self.path.clone().ok_or_else(|| {
            (
                "not_open".to_string(),
                "the document has no file to reload".to_string(),
            )
        })?;
        let selected = self.selected;
        self.open(&path)?;
        let count = self.doc.as_ref().map_or(0, UtilityDoc::option_count);
        if let Some(s) = selected.filter(|s| *s < count) {
            self.selected = Some(s);
        }
        self.toast = format!("reloaded {} from disk", path.display());
        Ok(())
    }

    /// Saves to `path` (or the open path) through the editor's checked save
    /// (`crate::atomic_write::save_checked`, ADR-8691), with default [`SaveOptions`] and no undo
    /// step. The editor's own Save, Save all and `editor.utility_save` use [`save_document`],
    /// which also makes the write undoable. Returns the path.
    ///
    /// # Errors
    ///
    /// See [`save_document`].
    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf, (&'static str, String)> {
        self.save_inner(path, SaveOptions::default()).map(|r| r.path)
    }

    /// The checked save: an unchanged document keeps the file's bytes (nothing is written, or Save
    /// as copies them); a changed one writes the canonical text, unless the file changed on disk.
    fn save_inner(
        &mut self,
        path: Option<&Path>,
        options: SaveOptions,
    ) -> Result<SaveRecord, (&'static str, String)> {
        let Some(doc) = self.doc.as_ref() else {
            return Err(("not_open", "no utility document is open".into()));
        };
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .ok_or_else(|| ("save_failed", "no path: pass one to save as".to_string()))?;
        if UtilityKind::of_path(&path.to_string_lossy()) != Some(doc.kind()) {
            return Err((
                "save_failed",
                format!("{} is not a {} path", path.display(), doc.kind().suffix()),
            ));
        }
        if let Some(issue) = doc.issue() {
            return Err(("invalid_asset", format!("{}: {}", issue.code, issue.message)));
        }
        // Unchanged since it was read or written: the file's own bytes are the save (ADR-8691).
        let untouched =
            self.saved.as_ref() == Some(doc) && self.disk.as_ref().is_some_and(|d| d.bytes.is_some());
        let edited = if untouched {
            None
        } else {
            if !self.unknown_fields.is_empty() && !options.drop_unknown_fields {
                return Err((
                    "unknown_field",
                    format!(
                        "the file has fields the {} format does not know: {}; saving this edit would drop \
                         them (fix the file, which reloads, or save with drop_unknown_fields)",
                        doc.kind().suffix(),
                        self.unknown_fields.join(", ")
                    ),
                ));
            }
            Some(
                doc.to_canonical()
                    .map_err(|(code, message)| ("invalid_asset", format!("{code}: {message}")))?,
            )
        };
        let outcome = match crate::atomic_write::save_checked(
            &path,
            self.disk.as_ref(),
            edited.as_deref().map(str::as_bytes),
            options.overwrite,
        ) {
            Ok(outcome) => outcome,
            Err(e) => {
                if matches!(e, crate::atomic_write::CheckedSaveError::Conflict { .. }) {
                    self.disk_conflict = true;
                }
                self.toast = e.to_string();
                return Err((e.code(), e.to_string()));
            }
        };
        let after_saved = doc.clone();
        let record = SaveRecord {
            path: path.clone(),
            wrote: outcome.wrote,
            replaced: outcome.replaced,
            written: outcome.base.bytes.clone().unwrap_or_default(),
            before_saved: self.saved.clone(),
            before_disk: self.disk.clone(),
            before_path: self.path.clone(),
            after_saved: after_saved.clone(),
        };
        if let UtilityDoc::Utility(def) = &after_saved {
            self.push_pending = Some(def.clone());
        }
        if edited.is_some() {
            self.unknown_fields.clear();
        }
        self.saved = Some(after_saved);
        self.disk = Some(outcome.base);
        self.disk_conflict = false;
        self.path = Some(path.clone());
        self.toast = if record.wrote {
            format!("saved {}", path.display())
        } else {
            format!("{} is up to date", path.display())
        };
        Ok(record)
    }
}

/// Saves the open document (the panel's Save and Save as, Save all, `editor.utility_save`): the
/// checked save of ADR-8691, and, when it wrote, an undo step that puts the previous file bytes
/// back. The step joins the panel's own edit on top of the undo stack, so one undo reverts the edit
/// and the save together; otherwise it is a step of its own.
///
/// # Errors
///
/// `(reason, message)`: `not_open`; `invalid_asset` (the runtime would refuse the file);
/// `disk_changed` (the file changed on disk since it was opened or saved: reload it, keep yours with
/// [`SaveOptions::overwrite`], or save as another path); `unknown_field` (the opened `.utility.ron`
/// has fields the format does not know and the edit would drop them); `save_failed` (no path, a
/// suffix of the other format, or a failed read or write).
pub fn save_document(
    world: &mut World,
    path: Option<&Path>,
    options: SaveOptions,
) -> Result<Saved, (&'static str, String)> {
    let (record, session) = {
        let mut editor = world.get_resource_or_insert_with(UtilityEditor::default);
        let record = editor.save_inner(path, options)?;
        (record, editor.session)
    };
    let saved = Saved {
        path: record.path.clone(),
        wrote: record.wrote,
    };
    if !record.wrote {
        return Ok(saved);
    }
    let step = UtilitySave {
        session,
        path: record.path,
        before_bytes: record.replaced,
        after_bytes: record.written,
        before_saved: record.before_saved,
        before_disk: record.before_disk,
        before_path: record.before_path,
        after_saved: record.after_saved,
    };
    let mut stack = world.get_resource_or_insert_with(UndoStack::new);
    let joins = stack.top().is_some_and(|top| {
        (top as &dyn std::any::Any)
            .downcast_ref::<UtilityEdit>()
            .is_some_and(|e| e.session == session)
    });
    if joins {
        stack.join_top(Box::new(step));
    } else {
        stack.push(Box::new(step));
        stack.seal();
    }
    Ok(saved)
}

/// Where [`save_document`] saved, and whether it wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The file.
    pub path: PathBuf,
    /// `false`: the file already held exactly the bytes to save (an unchanged document), so
    /// nothing was written.
    pub wrote: bool,
}

/// A save on the undo stack (ADR-8691): undo puts the file's previous bytes back (and hands the
/// restored `.utility.ron` to the play world), redo writes the saved bytes again. Either refuses to
/// write when the file changed on disk since, and says so. A save that created the file is not
/// deleted by undo: the file stays and the document counts as unsaved.
struct UtilitySave {
    session: u64,
    path: PathBuf,
    /// The bytes the save replaced (`None`: it created the file).
    before_bytes: Option<Vec<u8>>,
    after_bytes: Vec<u8>,
    before_saved: Option<UtilityDoc>,
    before_disk: Option<crate::atomic_write::DiskBase>,
    before_path: Option<PathBuf>,
    after_saved: UtilityDoc,
}

impl UtilitySave {
    /// Writes the step's other bytes over the ones it expects on disk (checked) and moves the
    /// editor's saved state with it.
    fn restore(&self, world: &mut World, undo: bool) {
        let mut editor = world.get_resource_or_insert_with(UtilityEditor::default);
        if editor.session != self.session {
            editor.toast = "that undo step belongs to a document that is no longer open".into();
            return;
        }
        // An undo never deletes a file the save created, so a redo then finds the saved bytes.
        let (expected, to) = if undo {
            (self.after_bytes.clone(), self.before_bytes.clone())
        } else {
            (
                self.before_bytes
                    .clone()
                    .unwrap_or_else(|| self.after_bytes.clone()),
                Some(self.after_bytes.clone()),
            )
        };
        let shown = self.path.display().to_string();
        let written = match &to {
            Some(to) => {
                let base = crate::atomic_write::DiskBase::new(&self.path, expected);
                match crate::atomic_write::save_checked(&self.path, Some(&base), Some(to), false) {
                    Ok(outcome) => Some(outcome.base),
                    Err(e) => {
                        editor.disk_conflict =
                            matches!(e, crate::atomic_write::CheckedSaveError::Conflict { .. });
                        editor.toast = format!(
                            "{} did not {} {shown}: {e}",
                            if undo { "undo" } else { "redo" },
                            if undo { "restore" } else { "rewrite" }
                        );
                        return;
                    }
                }
            }
            None => None,
        };
        let save_as = self
            .before_path
            .as_deref()
            .is_some_and(|before| before != self.path.as_path());
        if !undo {
            editor.saved = Some(self.after_saved.clone());
            editor.path = Some(self.path.clone());
            editor.disk = written;
            editor.toast = format!("redo saved {shown} again");
        } else if save_as {
            // Undo of a Save as: back on the original file, as it was before.
            editor.saved = self.before_saved.clone();
            editor.path = self.before_path.clone();
            editor.disk = self.before_disk.clone();
            editor.toast = match &to {
                Some(_) => format!("undo restored {shown}"),
                None => format!("undo keeps {shown}: the Save as created it"),
            };
        } else if let Some(base) = written {
            // The previous saved state when the save replaced exactly the bytes it was read from;
            // otherwise the file holds text the document never had (dirty).
            let replaced_base = self.before_disk.as_ref().is_some_and(|d| d.bytes == base.bytes);
            editor.saved = if replaced_base {
                self.before_saved.clone()
            } else {
                None
            };
            editor.disk = Some(base);
            editor.toast = format!("undo restored {shown}");
        } else {
            // Undo of the save that created the file: the file stays, the document is unsaved.
            editor.saved = None;
            editor.toast = format!("undo keeps {shown}: the save created it");
        }
        editor.disk_conflict = false;
        // The play world runs the open file: after undoing a Save as that is another file.
        if !(undo && save_as)
            && UtilityKind::of_path(&self.path.to_string_lossy()) == Some(UtilityKind::Utility)
            && let Some(to) = &to
            && let Ok(text) = std::str::from_utf8(to)
            && let Ok(UtilityDoc::Utility(def)) = UtilityDoc::parse(UtilityKind::Utility, text)
        {
            editor.push_pending = Some(def);
        }
    }
}

impl EditorCommand for UtilitySave {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::UTILITY,
            self.session,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        self.restore(world, false);
    }

    fn revert(&mut self, world: &mut World) {
        self.restore(world, true);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Utility AI: save {}", self.path.display())
    }
}

/// Fields of `text` (a `.utility.ron`) the format does not know: keys the file has that the
/// runtime's own text of what it parsed (`def`) lacks, as paths like `actions[0].weigth`. The
/// writer emits every field, so a missing key is one serde ignored. Empty when either text does
/// not read as plain RON data.
fn unknown_utility_fields(text: &str, def: &UtilityAiDef) -> Vec<String> {
    let Ok(canonical) = def.to_ron() else {
        return Vec::new();
    };
    let (Ok(file), Ok(known)) = (
        ron::from_str::<ron::Value>(text),
        ron::from_str::<ron::Value>(&canonical),
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    unknown_keys(&file, &known, String::new(), &mut out);
    out
}

fn unknown_keys(file: &ron::Value, known: &ron::Value, at: String, out: &mut Vec<String>) {
    use ron::Value;
    match (file, known) {
        (Value::Map(file), Value::Map(known)) => {
            for (key, value) in file.iter() {
                let name = match key {
                    Value::String(s) => s.clone(),
                    other => format!("{other:?}"),
                };
                let path = if at.is_empty() {
                    name
                } else {
                    format!("{at}.{name}")
                };
                match known.get(key) {
                    Some(k) => unknown_keys(value, k, path, out),
                    None => out.push(path),
                }
            }
        }
        (Value::Seq(file), Value::Seq(known)) => {
            for (i, (f, k)) in file.iter().zip(known).enumerate() {
                unknown_keys(f, k, format!("{at}[{i}]"), out);
            }
        }
        (Value::Option(Some(f)), Value::Option(Some(k))) => unknown_keys(f, k, at, out),
        _ => {}
    }
}

/// The watcher's hook for a changed `.utility.ron` / `.detutility.ron` (`crate::asset_watch`,
/// ADR-8691): when it is the open document's file and its bytes differ from what the editor read or
/// last wrote (not the editor's own save), a clean document reloads, a document with unsaved edits
/// shows the Reload / Keep mine / Save as prompt. Public so a test can deliver a change.
pub fn on_file_changed(world: &mut World, path: &Path) {
    let Some(mut editor) = world.get_resource_mut::<UtilityEditor>() else {
        return;
    };
    let Some(open) = editor.path.clone() else {
        return;
    };
    if !same_file(&open, path) {
        return;
    }
    if editor.disk.is_none() || !editor.disk_changed() {
        return;
    }
    if editor.dirty() {
        editor.disk_conflict = true;
        editor.toast = format!(
            "{} changed on disk: Reload discards your edits, Keep mine overwrites it, or Save as",
            open.display()
        );
        return;
    }
    if let Err((code, message)) = editor.reload() {
        editor.disk_conflict = true;
        editor.toast = format!(
            "{} changed on disk and does not reload ({code}): {message}",
            open.display()
        );
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Resolves a user path: absolute as given, otherwise under the project root.
#[must_use]
pub fn resolve_path(world: &World, path: &str) -> PathBuf {
    crate::bt_editor::resolve_path(world, path)
}

/// A snapshot edit of the document on the shared undo stack. It belongs to the document it was made
/// in: once another document is open it does nothing.
pub struct UtilityEdit {
    label: String,
    merge_key: Option<String>,
    session: u64,
    before: UtilityDoc,
    after: UtilityDoc,
}

impl UtilityEdit {
    fn set(world: &mut World, session: u64, doc: &UtilityDoc) {
        let mut editor = world.get_resource_or_insert_with(UtilityEditor::default);
        if editor.session != session {
            editor.toast = "that undo step belongs to a document that is no longer open".into();
            return;
        }
        let count = doc.option_count();
        editor.doc = Some(doc.clone());
        editor.revision += 1;
        if editor.selected.is_some_and(|s| s >= count) {
            editor.selected = count.checked_sub(1);
        }
    }
}

impl EditorCommand for UtilityEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::UTILITY,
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
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<UtilityEdit>() else {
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
        format!("Utility AI: {}", self.label)
    }
}

/// Applies `ops` to the open document as one undo step (merged with the previous step when both
/// carry the same `merge_key`, e.g. dragging one value). When nothing changed, the document and
/// the stack stay.
///
/// # Errors
///
/// `not_open` when no document is open (as a `bad_op`-shaped error with reason `not_open`), or the
/// errors of [`apply_ops`].
pub fn edit(
    world: &mut World,
    label: &str,
    merge_key: Option<String>,
    ops: &[UtilityOp],
) -> Result<(), UtilityEditError> {
    let (before, session) = {
        let editor = world.get_resource_or_insert_with(UtilityEditor::default);
        match editor.doc.clone() {
            Some(doc) => (doc, editor.session),
            None => {
                return Err(UtilityEditError {
                    reason: "not_open",
                    op_index: None,
                    code: None,
                    message: "no utility document is open".into(),
                });
            }
        }
    };
    let after = apply_ops(&before, ops)?;
    if after == before {
        return Ok(());
    }
    let mut command = UtilityEdit {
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

/// One option's row in a preview: its score and each consideration's input and output.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewOption {
    /// The option's name.
    pub name: String,
    /// Its score (the runtime's).
    pub score: f32,
    /// Whether it could be picked (`.utility.ron`: eligible; `.detutility.ron`: always).
    pub eligible: bool,
    /// `(input, raw, curve output)` per consideration, in order.
    pub considerations: Vec<(String, f32, f32)>,
}

/// The runtime's decision for typed-in input values.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Preview {
    /// Every option, in declaration order.
    pub options: Vec<PreviewOption>,
    /// The option the runtime picks.
    pub winner: Option<String>,
}

/// What the runtime decides for `inputs` (name → raw value; a missing name reads as the runtime's
/// default for a missing input): `regia_ai::Reasoner::explain` over a blackboard of those values at
/// `now` 0 for `.utility.ron`, `score_options_idx` + `ArgMaxIdx` over `UtilityCatalogue::explain` for
/// `.detutility.ron`. `None` for an invalid document.
#[must_use]
pub fn preview(doc: &UtilityDoc, inputs: &[(String, f32)]) -> Option<Preview> {
    let _span = tracing::debug_span!(target: "regia_editor", "utility_editor_preview").entered();
    match doc {
        UtilityDoc::Utility(def) => {
            let reasoner = Reasoner::new(def).ok()?;
            let mut board = Blackboard::new();
            for (key, value) in inputs {
                board.insert(key.clone(), *value);
            }
            Some(report_preview(&reasoner.explain(&board, 0.0)))
        }
        UtilityDoc::DetUtility(file) => {
            let catalogue = UtilityCatalogue::from_file(file).ok()?;
            let values: Vec<f32> = catalogue
                .inputs()
                .iter()
                .map(|d| inputs.iter().find(|(n, _)| *n == d.name).map_or(0.0, |(_, v)| *v))
                .collect();
            let mut scores = Vec::new();
            score_options_idx(&catalogue, &values, |_| true, |_| 1.0, &mut scores);
            let mut decision = None;
            ArgMaxIdx.commit(&mut decision, &scores);
            let options = (0..catalogue.options().len())
                .filter_map(|i| u16::try_from(i).ok())
                .filter_map(|i| catalogue.explain(OptionIdx(i), &values))
                .map(|e: OptionExplain| PreviewOption {
                    name: e.option,
                    score: e.score,
                    eligible: true,
                    considerations: e
                        .considerations
                        .into_iter()
                        .map(|c| (c.input, c.raw, c.value))
                        .collect(),
                })
                .collect();
            Some(Preview {
                options,
                winner: decision.and_then(|idx| catalogue.option_name(idx).map(str::to_string)),
            })
        }
    }
}

/// A `.utility.ron` decision report as preview rows.
#[must_use]
pub fn report_preview(report: &DecisionReport) -> Preview {
    Preview {
        options: report
            .actions
            .iter()
            .map(|a| PreviewOption {
                name: a.name.clone(),
                score: a.score,
                eligible: a.eligible,
                considerations: a
                    .considerations
                    .iter()
                    .map(|c| (c.key.clone(), c.raw_input, c.curve_output))
                    .collect(),
            })
            .collect(),
        winner: report.selected.clone(),
    }
}

/// Why a piecewise point edit was refused. The document is left unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiecewiseEditError {
    /// `index` or `to` is outside the point list.
    Missing,
    /// A delete would leave fewer than two points.
    TooFew,
    /// A coordinate is not finite.
    NonFinite,
    /// The x values would not be strictly increasing.
    InvalidOrder,
}

impl PiecewiseEditError {
    /// The sentence the panel shows for this refusal.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Missing => "that point is not on the curve",
            Self::TooFew => "a piecewise curve needs at least two points",
            Self::NonFinite => "a piecewise point must be finite",
            Self::InvalidOrder => "piecewise x values must be strictly increasing",
        }
    }
}

/// One typed edit of a piecewise curve's points (`[x, y]`, x strictly increasing).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PiecewiseEdit {
    /// Set point `index` to `(x, y)`.
    Set {
        /// Which point to replace.
        index: usize,
        /// The new x. It must stay strictly between the neighboring x values.
        x: f32,
        /// The new y.
        y: f32,
    },
    /// Append a point that keeps x strictly increasing. An empty list becomes `(0, 0), (1, 1)`.
    Add,
    /// Remove point `index`.
    Delete {
        /// Which point to remove.
        index: usize,
    },
    /// Move the point at `index` to position `to` (the index after the point is removed).
    Move {
        /// Which point to move.
        index: usize,
        /// Where it lands after the point is removed from its old index.
        to: usize,
    },
}

/// Applies `edit` to `points`. The result has at least two finite points and strictly increasing x.
///
/// # Errors
///
/// [`PiecewiseEditError`] when the edit would break that rule, or names a missing point. `points`
/// itself is not modified; the caller keeps the previous list.
pub fn apply_piecewise_edit(
    points: &[[f32; 2]],
    edit: PiecewiseEdit,
) -> Result<Vec<[f32; 2]>, PiecewiseEditError> {
    match edit {
        PiecewiseEdit::Add => append_piecewise_point(points),
        PiecewiseEdit::Delete { index } => {
            if points.len() <= 2 {
                return Err(PiecewiseEditError::TooFew);
            }
            if index >= points.len() {
                return Err(PiecewiseEditError::Missing);
            }
            let mut out = points.to_vec();
            out.remove(index);
            check_piecewise_points(&out)?;
            Ok(out)
        }
        PiecewiseEdit::Set { index, x, y } => {
            if index >= points.len() {
                return Err(PiecewiseEditError::Missing);
            }
            if !x.is_finite() || !y.is_finite() {
                return Err(PiecewiseEditError::NonFinite);
            }
            let mut out = points.to_vec();
            out[index] = [x, y];
            check_piecewise_points(&out)?;
            Ok(out)
        }
        PiecewiseEdit::Move { index, to } => {
            if index >= points.len() || to >= points.len() {
                return Err(PiecewiseEditError::Missing);
            }
            let mut out = points.to_vec();
            let point = out.remove(index);
            out.insert(to, point);
            check_piecewise_points(&out)?;
            Ok(out)
        }
    }
}

fn append_piecewise_point(points: &[[f32; 2]]) -> Result<Vec<[f32; 2]>, PiecewiseEditError> {
    if points.is_empty() {
        return Ok(vec![[0.0, 0.0], [1.0, 1.0]]);
    }
    check_piecewise_finite(points)?;
    let last = points[points.len() - 1];
    let x = next_piecewise_x(last[0])?;
    let mut out = points.to_vec();
    out.push([x, last[1]]);
    check_piecewise_points(&out)?;
    Ok(out)
}

/// The next x strictly above `prev`: `prev + 0.1` when that value is finite and greater, otherwise
/// the next representable finite `f32` above `prev`.
fn next_piecewise_x(prev: f32) -> Result<f32, PiecewiseEditError> {
    let stepped = prev + 0.1;
    if stepped.is_finite() && stepped > prev {
        return Ok(stepped);
    }
    let bits = prev.to_bits();
    let next = if prev.is_sign_negative() {
        f32::from_bits(bits.saturating_sub(1))
    } else {
        f32::from_bits(bits.saturating_add(1))
    };
    if next.is_finite() && next > prev {
        Ok(next)
    } else {
        Err(PiecewiseEditError::NonFinite)
    }
}

fn check_piecewise_finite(points: &[[f32; 2]]) -> Result<(), PiecewiseEditError> {
    if points.iter().any(|p| !p[0].is_finite() || !p[1].is_finite()) {
        Err(PiecewiseEditError::NonFinite)
    } else {
        Ok(())
    }
}

fn check_piecewise_points(points: &[[f32; 2]]) -> Result<(), PiecewiseEditError> {
    if points.len() < 2 {
        return Err(PiecewiseEditError::TooFew);
    }
    check_piecewise_finite(points)?;
    for pair in points.windows(2) {
        if pair[0][0] >= pair[1][0] {
            return Err(PiecewiseEditError::InvalidOrder);
        }
    }
    Ok(())
}

/// Every input name the preview asks a value for: the `.utility.ron` blackboard keys the
/// considerations read (sorted, unique) or the `.detutility.ron` inputs in index order.
#[must_use]
pub fn preview_inputs(doc: &UtilityDoc) -> Vec<String> {
    match doc {
        UtilityDoc::Utility(def) => {
            let mut keys: Vec<String> = def
                .actions
                .iter()
                .flat_map(|a| a.considerations.iter().map(|c| c.key.clone()))
                .collect();
            keys.sort();
            keys.dedup();
            keys
        }
        UtilityDoc::DetUtility(file) => file.inputs.iter().map(|d| d.name.clone()).collect(),
    }
}

/// Whether `reasoner_path` (under `assets/`) names the file `open` (the open document's path).
fn names_file(open: Option<&Path>, reasoner_path: &str) -> bool {
    !reasoner_path.is_empty() && open.is_some_and(|open| open.ends_with(Path::new(reasoner_path)))
}

/// Editor-loop hook, once per frame: while the game plays, lists the play world's utility reasoners,
/// hands a just-saved `.utility.ron` to the play world, and copies the watched reasoner's decision
/// into [`UtilityEditor::live`]; with no play session it clears them. Does nothing until the editor
/// resource exists (the panel was opened).
pub fn pump(edit: &mut World, session: Option<&mut PieSession>) {
    pump_world(edit, session.map(|s| s.app.world_mut()));
}

/// [`pump`] against any play world (the headless tests drive one directly).
pub fn pump_world(edit: &mut World, play: Option<&mut World>) {
    let Some(mut editor) = edit.get_resource_mut::<UtilityEditor>() else {
        return;
    };
    let Some(play) = play else {
        if !editor.agents.is_empty() || editor.live.is_some() {
            editor.agents.clear();
            editor.live = None;
        }
        return;
    };
    let _span = tracing::debug_span!(target: "regia_editor", "utility_editor_pump").entered();
    let mut rows: Vec<(u64, String, u64)> = {
        let mut query = play.query::<(Entity, &UtilityReasoner)>();
        query
            .iter(play)
            .map(|(e, r)| (e.to_bits(), r.path.clone(), r.decisions))
            .collect()
    };
    rows.sort_unstable_by_key(|(bits, _, _)| *bits);
    // A saved definition reaches the play world's slots of every reasoner running that file.
    if let Some(def) = editor.push_pending.take()
        && play.contains_resource::<UtilityDefs>()
    {
        let mut paths: Vec<String> = rows
            .iter()
            .filter(|(_, path, _)| names_file(editor.path.as_deref(), path))
            .map(|(_, path, _)| path.clone())
            .collect();
        paths.sort();
        paths.dedup();
        let mut defs = play.resource_mut::<UtilityDefs>();
        editor.pushed = paths
            .into_iter()
            .filter(|path| defs.insert(path.clone(), def.clone()).is_ok())
            .collect();
        if !editor.pushed.is_empty() {
            editor.toast = format!(
                "saved; running agents use it from the next step ({})",
                editor.pushed.join(", ")
            );
        }
    }
    let agents: Vec<u64> = rows.iter().map(|(bits, _, _)| *bits).collect();
    let watch = editor
        .watch
        .filter(|w| agents.contains(w))
        .or_else(|| {
            rows.iter()
                .find(|(_, path, _)| names_file(editor.path.as_deref(), path))
                .map(|(bits, _, _)| *bits)
        })
        .or_else(|| agents.first().copied());
    if editor.agents != agents {
        editor.agents = agents;
    }
    let Some(bits) = watch else {
        editor.live = None;
        return;
    };
    let Some(entity) = Entity::try_from_bits(bits) else {
        editor.live = None;
        return;
    };
    let (tick, now) = play
        .get_resource::<UtilityClock>()
        .map_or((0, 0.0), |c| (c.tick, c.now()));
    let decisions = rows.iter().find(|(b, _, _)| *b == bits).map_or(0, |(_, _, d)| *d);
    // Nothing moved since the last copy: keep it (no clone, no scoring).
    if editor
        .live
        .as_ref()
        .is_some_and(|l| l.entity == bits && l.tick == tick && l.decisions == decisions)
    {
        return;
    }
    let Some(reasoner) = play.get::<UtilityReasoner>(entity) else {
        editor.live = None;
        return;
    };
    let explain = play
        .get::<Blackboard>(entity)
        .and_then(|board| reasoner.explain(board, now));
    let matches_document = match (&editor.doc, reasoner.reasoner()) {
        (Some(UtilityDoc::Utility(def)), Some(running)) => running.def() == def,
        _ => false,
    };
    editor.live = Some(LiveView {
        entity: bits,
        path: reasoner.path.clone(),
        current_action: reasoner.current_action.clone(),
        decisions,
        tick,
        now,
        matches_document,
        last_decision: reasoner.last_report().cloned(),
        explain,
    });
}
