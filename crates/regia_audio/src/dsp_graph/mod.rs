// SPDX-License-Identifier: MPL-2.0
//! The project's DSP graph document, `config/audio_graph.ron` (registry name `dsp-graph`, v1;
//! `docs/specs/130-audio-dsp-graph.md` § 4, ADR-10313, `docs/formats/audio-graph-ron.md`).
//!
//! This module is the *format* only: the typed document ([`AudioGraphDef`]), its reader
//! ([`AudioGraphDef::from_ron`]: the version is peeked before the typed parse and unknown fields are
//! refused, ADR-8553), its canonical writer ([`AudioGraphDef::to_ron`]) and its checks
//! ([`AudioGraphDef::validate`], [`AudioGraphDef::validate_targets`]). Nothing here touches kira or
//! the mixer: the modulation runtime that evaluates the document is a separate module.
//!
//! A document holds control-rate **modulators** (constant, LFO, seeded stepped random, bus-meter
//! follower, patch parameter, game-set value), **modulations** that route a modulator onto a live
//! target (bus volume, bus filter cutoff, send level, patch parameter) with an amount and an optional
//! curve, and the canvas **layout** of the editor's DSP graph panel. The bus tree (`config/audio.ron`,
//! `audio-buses`) and patches (`.audiopatch.ron`) are not stored here and do not change.
//!
//! # Example
//!
//! ```
//! use regia_audio::dsp_graph::{AudioGraphDef, DspTarget, LfoDef, LfoShape, ModulationDef, ModulatorDef, ModulatorSource};
//!
//! let mut graph = AudioGraphDef::default();
//! graph.modulators.push(ModulatorDef::new(
//!     "wind",
//!     ModulatorSource::Lfo(LfoDef { shape: LfoShape::Sine, rate_hz: 0.11, phase: 0.0 }),
//! ));
//! graph.modulations.push(ModulationDef::new(
//!     DspTarget::BusFilterCutoff { bus: "Ambience".into() },
//!     "wind",
//!     2200.0,
//! ));
//! assert!(graph.validate().is_empty());
//! let text = graph.to_ron().expect("writes");
//! assert_eq!(AudioGraphDef::from_ron(&text).expect("reads"), graph);
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Registry name of the format (`regia upgrade-project`, `cargo xtask check-formats`).
pub const DSP_GRAPH_FORMAT: &str = "dsp-graph";

/// The `dsp-graph` version this build reads and writes. Version 1 is the first: there is nothing to
/// migrate, and a newer file is refused ([`codes::NEWER_FORMAT`]).
pub const DSP_GRAPH_FORMAT_VERSION: u32 = 1;

/// The document's project path.
pub const DSP_GRAPH_PATH: &str = "config/audio_graph.ron";

/// The document's file name (the whole name `regia upgrade-project` classifies it by).
pub const DSP_GRAPH_FILE_NAME: &str = "audio_graph.ron";

/// Default modulation write rate, in ticks per second.
pub const DEFAULT_TICK_HZ: u32 = 60;

/// Lowest legal [`AudioGraphDef::tick_hz`].
pub const MIN_TICK_HZ: u32 = 1;

/// Highest legal [`AudioGraphDef::tick_hz`].
pub const MAX_TICK_HZ: u32 = 240;

/// Most modulators one document may hold.
pub const MAX_MODULATORS: usize = 64;

/// Most modulations one document may hold.
pub const MAX_MODULATIONS: usize = 256;

/// Longest modulator (or game parameter) name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;

/// Highest LFO or stepped-random rate, in Hz (the lowest is anything above 0).
pub const MAX_RATE_HZ: f32 = 20.0;

/// Longest bus-meter follower attack or release time, in seconds.
pub const MAX_FOLLOWER_SECS: f32 = 5.0;

/// Default bus-meter follower attack time, in seconds.
pub const DEFAULT_ATTACK_SECS: f32 = 0.01;

/// Default bus-meter follower release time, in seconds.
pub const DEFAULT_RELEASE_SECS: f32 = 0.1;

/// Fewest points a modulation curve may have (a polyline is at least one segment).
pub const MIN_CURVE_POINTS: usize = 2;

/// Largest document text the reader parses, in bytes.
pub const MAX_DSP_GRAPH_TEXT_BYTES: usize = 1 << 20;

/// The error codes this module returns (lowercase ascii, digits and `_`; spec 130 § 8). The agent
/// methods of the editor and the runtime return the same codes.
pub mod codes {
    /// The file's `format_version` is newer than this build reads.
    pub const NEWER_FORMAT: &str = "dsp_graph_newer_format";
    /// The file is not a `dsp-graph` document: RON syntax, a missing or unknown field, a wrong type,
    /// an unsupported older version, or text over the size cap.
    pub const PARSE_FAILED: &str = "dsp_graph_parse_failed";
    /// A modulation targets a parameter that has no live handle (anything but the four v1 targets).
    pub const PARAM_NOT_LIVE: &str = "dsp_param_not_live";
    /// A name is blank, too long, holds a control character, or repeats another modulator's name.
    pub const BAD_NAME: &str = "dsp_bad_name";
    /// A number is not finite or outside its range, or a modulator has no kind or more than one.
    pub const BAD_VALUE: &str = "dsp_bad_value";
    /// A modulation's `from` names no modulator.
    pub const UNKNOWN_MODULATOR: &str = "dsp_unknown_modulator";
    /// A target or bus-meter source names a bus the bus tree does not have.
    pub const UNKNOWN_BUS: &str = "dsp_unknown_bus";
    /// A send-level target names a send route its bus does not have.
    pub const UNKNOWN_SEND: &str = "dsp_unknown_send";
    /// A target or patch-parameter source names a patch the project does not have.
    pub const UNKNOWN_PATCH: &str = "dsp_unknown_patch";
    /// A target or patch-parameter source names a parameter its patch does not declare.
    pub const UNKNOWN_PARAM: &str = "dsp_unknown_param";
    /// More than [`super::MAX_MODULATORS`] modulators.
    pub const TOO_MANY_MODULATORS: &str = "dsp_too_many_modulators";
    /// More than [`super::MAX_MODULATIONS`] modulations.
    pub const TOO_MANY_MODULATIONS: &str = "dsp_too_many_modulations";
    /// A curve's x values do not strictly increase.
    pub const CURVE_NOT_SORTED: &str = "dsp_curve_not_sorted";
}

fn default_tick_hz() -> u32 {
    DEFAULT_TICK_HZ
}

fn default_attack_secs() -> f32 {
    DEFAULT_ATTACK_SECS
}

fn default_release_secs() -> f32 {
    DEFAULT_RELEASE_SECS
}

fn default_enabled() -> bool {
    true
}

/// serde's `skip_serializing_if` passes the field by reference.
fn is_true(value: &bool) -> bool {
    *value
}

/// The whole `config/audio_graph.ron` document (`dsp-graph` v1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioGraphDef {
    /// The format version; [`DSP_GRAPH_FORMAT_VERSION`] for every file this build writes.
    pub format_version: u32,
    /// The modulation write cap, in ticks per second ([`MIN_TICK_HZ`]`..=`[`MAX_TICK_HZ`]).
    #[serde(default = "default_tick_hz")]
    pub tick_hz: u32,
    /// The control-rate sources, at most [`MAX_MODULATORS`]; names are unique.
    #[serde(default)]
    pub modulators: Vec<ModulatorDef>,
    /// The routes from a modulator onto a live target, at most [`MAX_MODULATIONS`], evaluated in
    /// this order (sums commute; the order keeps round trips stable).
    #[serde(default)]
    pub modulations: Vec<ModulationDef>,
    /// The DSP graph panel's canvas (shared content, not user state).
    #[serde(default)]
    pub layout: DspGraphLayout,
}

impl Default for AudioGraphDef {
    /// An empty graph at the current version (what `editor.dsp_new` writes).
    fn default() -> Self {
        Self {
            format_version: DSP_GRAPH_FORMAT_VERSION,
            tick_hz: DEFAULT_TICK_HZ,
            modulators: Vec::new(),
            modulations: Vec::new(),
            layout: DspGraphLayout::default(),
        }
    }
}

/// One control-rate source. Exactly one of the kind fields is set; the reader refuses a modulator
/// with none or with several ([`codes::BAD_VALUE`]). Build one with [`ModulatorDef::new`] and read
/// its kind with [`ModulatorDef::source`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModulatorDef {
    /// Unique among the document's modulators; not blank, at most [`MAX_NAME_BYTES`] bytes, no
    /// control characters. Modulations name their source by it.
    pub name: String,
    /// A fixed value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<ConstantDef>,
    /// A periodic waveform at −1..=1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfo: Option<LfoDef>,
    /// A seeded stepped-random value at −1..=1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub random: Option<RandomDef>,
    /// A bus meter figure through an attack/release follower, in dB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_meter: Option<BusMeterDef>,
    /// A patch parameter's current smoothed value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_param: Option<PatchParamSourceDef>,
    /// A value the game sets (`Audio::dsp_set`); 0 until set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_param: Option<GameParamDef>,
}

/// The kind of a [`ModulatorDef`], as one value: what [`ModulatorDef::new`] takes and
/// [`ModulatorDef::source`] returns.
#[derive(Clone, Debug, PartialEq)]
pub enum ModulatorSource {
    /// `constant`.
    Constant(ConstantDef),
    /// `lfo`.
    Lfo(LfoDef),
    /// `random`.
    Random(RandomDef),
    /// `bus_meter`.
    BusMeter(BusMeterDef),
    /// `patch_param`.
    PatchParam(PatchParamSourceDef),
    /// `game_param`.
    GameParam(GameParamDef),
}

impl ModulatorSource {
    /// The kind's field name in the file (`constant`, `lfo`, `random`, `bus_meter`, `patch_param`,
    /// `game_param`).
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Constant(_) => "constant",
            Self::Lfo(_) => "lfo",
            Self::Random(_) => "random",
            Self::BusMeter(_) => "bus_meter",
            Self::PatchParam(_) => "patch_param",
            Self::GameParam(_) => "game_param",
        }
    }
}

impl ModulatorDef {
    /// A modulator named `name` of the given kind.
    #[must_use]
    pub fn new(name: impl Into<String>, source: ModulatorSource) -> Self {
        let mut def = Self {
            name: name.into(),
            ..Self::default()
        };
        match source {
            ModulatorSource::Constant(v) => def.constant = Some(v),
            ModulatorSource::Lfo(v) => def.lfo = Some(v),
            ModulatorSource::Random(v) => def.random = Some(v),
            ModulatorSource::BusMeter(v) => def.bus_meter = Some(v),
            ModulatorSource::PatchParam(v) => def.patch_param = Some(v),
            ModulatorSource::GameParam(v) => def.game_param = Some(v),
        }
        def
    }

    /// The kind fields that are set, in file order.
    fn kinds(&self) -> Vec<&'static str> {
        let mut kinds = Vec::new();
        if self.constant.is_some() {
            kinds.push("constant");
        }
        if self.lfo.is_some() {
            kinds.push("lfo");
        }
        if self.random.is_some() {
            kinds.push("random");
        }
        if self.bus_meter.is_some() {
            kinds.push("bus_meter");
        }
        if self.patch_param.is_some() {
            kinds.push("patch_param");
        }
        if self.game_param.is_some() {
            kinds.push("game_param");
        }
        kinds
    }

    /// The modulator's kind, or `None` when no kind field or more than one is set (a document
    /// [`AudioGraphDef::validate`] refuses).
    #[must_use]
    pub fn source(&self) -> Option<ModulatorSource> {
        if self.kinds().len() != 1 {
            return None;
        }
        self.constant
            .clone()
            .map(ModulatorSource::Constant)
            .or_else(|| self.lfo.clone().map(ModulatorSource::Lfo))
            .or_else(|| self.random.clone().map(ModulatorSource::Random))
            .or_else(|| self.bus_meter.clone().map(ModulatorSource::BusMeter))
            .or_else(|| self.patch_param.clone().map(ModulatorSource::PatchParam))
            .or_else(|| self.game_param.clone().map(ModulatorSource::GameParam))
    }
}

/// `constant`: always [`ConstantDef::value`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstantDef {
    /// The value; finite.
    pub value: f32,
}

/// An LFO waveform. Every shape spans −1..=1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LfoShape {
    /// A sine.
    Sine,
    /// A triangle.
    Triangle,
    /// A rising saw.
    Saw,
    /// A square at −1 and 1.
    Square,
}

/// `lfo`: a periodic waveform.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LfoDef {
    /// The waveform.
    pub shape: LfoShape,
    /// Cycles per second, above 0 and at most [`MAX_RATE_HZ`].
    pub rate_hz: f32,
    /// The start phase as a fraction of a cycle, 0..=1.
    #[serde(default)]
    pub phase: f32,
}

/// `random`: a new uniform value in −1..=1 every `1 / rate_hz` seconds from a seeded sequence; the
/// same seed gives the same series.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RandomDef {
    /// Steps per second, above 0 and at most [`MAX_RATE_HZ`].
    pub rate_hz: f32,
    /// The sequence's seed.
    pub seed: u64,
}

/// Which bus meter figure a [`BusMeterDef`] follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MeterFigure {
    /// The peak level, in dB.
    PeakDb,
    /// The RMS level, in dB.
    RmsDb,
}

/// `bus_meter`: a bus's meter figure through a one-pole attack/release follower, in dB (the raw
/// figure, not re-centred).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusMeterDef {
    /// The metered bus (a bus or send bus of `config/audio.ron`).
    pub bus: String,
    /// The figure followed.
    pub figure: MeterFigure,
    /// The follower's attack time, 0..=[`MAX_FOLLOWER_SECS`] seconds.
    #[serde(default = "default_attack_secs")]
    pub attack_secs: f32,
    /// The follower's release time, 0..=[`MAX_FOLLOWER_SECS`] seconds.
    #[serde(default = "default_release_secs")]
    pub release_secs: f32,
}

/// `patch_param`: a patch parameter's current smoothed value, in the parameter's own units.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchParamSourceDef {
    /// The patch asset name (`audio/rover`).
    pub patch: String,
    /// The parameter's name in that patch.
    pub parameter: String,
}

/// `game_param`: a value the game sets by name; 0 until set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameParamDef {
    /// The name the game sets it by; the same rules as a modulator name.
    pub name: String,
}

/// A live target of a modulation. These four are exactly the values the mixer already has
/// tweenable handles for; anything else is refused at read ([`codes::PARAM_NOT_LIVE`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DspTarget {
    /// A bus's level: a dB offset added to the fader or snapshot level.
    BusVolume {
        /// The bus (or send bus).
        bus: String,
    },
    /// Every low- and high-pass cutoff on a bus, in Hz.
    BusFilterCutoff {
        /// The bus (or send bus).
        bus: String,
    },
    /// A send route's level: a dB offset.
    SendLevel {
        /// The sending bus.
        bus: String,
        /// The send bus the route feeds.
        send: String,
    },
    /// A patch parameter, in its own units.
    PatchParameter {
        /// The patch asset name.
        patch: String,
        /// The parameter's name in that patch.
        parameter: String,
    },
}

impl DspTarget {
    /// A short label naming the target, as validation issues carry it: `bus_volume(World)`,
    /// `bus_filter_cutoff(Ambience)`, `send_level(Sfx, Reverb)` or `patch_parameter(audio/rover, rpm)`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::BusVolume { bus } => format!("bus_volume({bus})"),
            Self::BusFilterCutoff { bus } => format!("bus_filter_cutoff({bus})"),
            Self::SendLevel { bus, send } => format!("send_level({bus}, {send})"),
            Self::PatchParameter { patch, parameter } => format!("patch_parameter({patch}, {parameter})"),
        }
    }
}

/// One route from a modulator onto a live target. Its contribution to the target in a tick is
/// `amount · curve(modulator value)` (spec 130 § 2.3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModulationDef {
    /// The live value modulated.
    pub target: DspTarget,
    /// The source modulator's name.
    pub from: String,
    /// Target units per unit of (curved) modulator value; finite.
    pub amount: f32,
    /// A polyline `(x, y)` over the modulator's value, at least [`MIN_CURVE_POINTS`] points with
    /// strictly increasing x; identity when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<Vec<(f32, f32)>>,
    /// A disabled modulation is kept in the document but contributes nothing (its target's base
    /// passes through untouched). Written only when `false`.
    #[serde(default = "default_enabled", skip_serializing_if = "is_true")]
    pub enabled: bool,
}

impl ModulationDef {
    /// An enabled modulation of `target` from the modulator `from`, with no curve.
    #[must_use]
    pub fn new(target: DspTarget, from: impl Into<String>, amount: f32) -> Self {
        Self {
            target,
            from: from.into(),
            amount,
            curve: None,
            enabled: true,
        }
    }
}

/// A canvas position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutPos {
    /// Horizontal canvas units; finite.
    pub x: f32,
    /// Vertical canvas units; finite.
    pub y: f32,
}

/// How the panel draws effect chains: inside their bus node, or as nodes of their own. Written as
/// the strings `"chain"` and `"free"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DspGraphView {
    /// Effects stacked inside their bus node, as the mixer dock lists them.
    #[default]
    Chain,
    /// Every effect is its own node on the wire between buses.
    Free,
}

impl DspGraphView {
    /// The spellings the file uses, in order.
    pub const NAMES: [&'static str; 2] = ["chain", "free"];

    /// The file spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chain => "chain",
            Self::Free => "free",
        }
    }

    /// The view of a file spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "chain" => Some(Self::Chain),
            "free" => Some(Self::Free),
            _ => None,
        }
    }
}

impl Serialize for DspGraphView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DspGraphView {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ViewVisitor;
        impl serde::de::Visitor<'_> for ViewVisitor {
            type Value = DspGraphView;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("the string \"chain\" or \"free\"")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<DspGraphView, E> {
                DspGraphView::parse(v).ok_or_else(|| E::unknown_variant(v, &DspGraphView::NAMES))
            }
        }
        deserializer.deserialize_str(ViewVisitor)
    }
}

/// The DSP graph panel's canvas state: content shared by everyone who opens the project.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DspGraphLayout {
    /// Node positions by node key (`bus:World`, `mod:wind`, ...).
    #[serde(default)]
    pub nodes: BTreeMap<String, LayoutPos>,
    /// Free-text notes on the canvas.
    #[serde(default)]
    pub notes: Vec<(LayoutPos, String)>,
    /// Chain or free view.
    #[serde(default)]
    pub view: DspGraphView,
    /// Layer node positions per patch: patch asset name → node key → position.
    #[serde(default)]
    pub patches: BTreeMap<String, BTreeMap<String, LayoutPos>>,
}

/// One validation finding (spec 130 § 9: `{code, message, modulator?, target?}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DspGraphIssue {
    /// One of [`codes`].
    pub code: &'static str,
    /// What is wrong, for people.
    pub message: String,
    /// The modulator the issue is about, when there is one.
    pub modulator: Option<String>,
    /// The modulation target the issue is about ([`DspTarget::label`]), when there is one.
    pub target: Option<String>,
}

impl DspGraphIssue {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            modulator: None,
            target: None,
        }
    }

    fn on_modulator(mut self, name: &str) -> Self {
        self.modulator = Some(name.to_owned());
        self
    }

    fn on_target(mut self, target: &DspTarget) -> Self {
        self.target = Some(target.label());
        self
    }
}

impl fmt::Display for DspGraphIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Why a document did not read or write.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum DspGraphError {
    /// The text is larger than [`MAX_DSP_GRAPH_TEXT_BYTES`].
    #[error("dsp-graph text is {bytes} bytes, more than the {max}-byte cap")]
    TextTooLarge {
        /// The text's size.
        bytes: usize,
        /// The cap.
        max: usize,
    },
    /// `format_version` is newer than this build reads.
    #[error(
        "dsp-graph format_version {found} is newer than this build reads (version {supported}): upgrade the engine"
    )]
    NewerFormat {
        /// The file's version.
        found: u32,
        /// [`DSP_GRAPH_FORMAT_VERSION`].
        supported: u32,
    },
    /// `format_version` is older than version 1 (no such version was ever written).
    #[error("dsp-graph format_version {found} is not a version this build reads (version {supported})")]
    UnsupportedVersion {
        /// The file's version.
        found: u32,
        /// [`DSP_GRAPH_FORMAT_VERSION`].
        supported: u32,
    },
    /// A field the format does not have. The error names it.
    #[error("dsp-graph field `{field}` is unknown{}", in_context(.context))]
    UnknownField {
        /// The unknown field's name.
        field: String,
        /// The struct it appeared in, when the reader knows it.
        context: Option<String>,
        /// The reader's full message (position and expected fields).
        detail: String,
    },
    /// A modulation target that has no live handle (`ReverbFeedback(..)`, ...).
    #[error(
        "dsp-graph target `{found}` is not a live parameter (live targets: BusVolume, BusFilterCutoff, SendLevel, PatchParameter): {detail}"
    )]
    ParamNotLive {
        /// The variant the file named.
        found: String,
        /// The reader's full message.
        detail: String,
    },
    /// Any other reader failure: RON syntax, a missing field, a wrong type.
    #[error("dsp-graph parse failed: {0}")]
    Parse(String),
    /// The document read but broke rules (every issue, in document order).
    #[error("dsp-graph document is invalid: {}", join_issues(.0))]
    Invalid(Vec<DspGraphIssue>),
    /// The writer failed.
    #[error("dsp-graph write failed: {0}")]
    Write(String),
}

fn in_context(context: &Option<String>) -> String {
    context
        .as_ref()
        .map_or_else(String::new, |c| format!(" in `{c}`"))
}

fn join_issues(issues: &[DspGraphIssue]) -> String {
    issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

impl DspGraphError {
    /// The error's code (one of [`codes`]); for [`DspGraphError::Invalid`] the first issue's.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NewerFormat { .. } => codes::NEWER_FORMAT,
            Self::ParamNotLive { .. } => codes::PARAM_NOT_LIVE,
            Self::Invalid(issues) => issues.first().map_or(codes::PARSE_FAILED, |i| i.code),
            Self::TextTooLarge { .. }
            | Self::UnsupportedVersion { .. }
            | Self::UnknownField { .. }
            | Self::Parse(_)
            | Self::Write(_) => codes::PARSE_FAILED,
        }
    }

    /// The validation issues, when the document read but broke rules.
    #[must_use]
    pub fn issues(&self) -> &[DspGraphIssue] {
        match self {
            Self::Invalid(issues) => issues,
            _ => &[],
        }
    }
}

/// `Ok` at the current version; the newer or unsupported error otherwise.
fn version_check(found: u32) -> Result<(), DspGraphError> {
    match found.cmp(&DSP_GRAPH_FORMAT_VERSION) {
        std::cmp::Ordering::Equal => Ok(()),
        std::cmp::Ordering::Greater => Err(DspGraphError::NewerFormat {
            found,
            supported: DSP_GRAPH_FORMAT_VERSION,
        }),
        std::cmp::Ordering::Less => Err(DspGraphError::UnsupportedVersion {
            found,
            supported: DSP_GRAPH_FORMAT_VERSION,
        }),
    }
}

/// The variant names of [`DspTarget`], to tell a not-live target from another unknown variant.
const TARGET_VARIANTS: [&str; 4] = ["BusVolume", "BusFilterCutoff", "SendLevel", "PatchParameter"];

/// Turns a RON reader error into the matching [`DspGraphError`].
fn parse_error(err: &ron::error::SpannedError) -> DspGraphError {
    let detail = err.to_string();
    match &err.code {
        ron::Error::NoSuchStructField { found, outer, .. } => DspGraphError::UnknownField {
            field: found.clone(),
            context: outer.clone(),
            detail,
        },
        ron::Error::NoSuchEnumVariant { expected, found, .. }
            if TARGET_VARIANTS.iter().all(|v| expected.contains(v)) =>
        {
            DspGraphError::ParamNotLive {
                found: found.clone(),
                detail,
            }
        }
        _ => DspGraphError::Parse(detail),
    }
}

impl AudioGraphDef {
    /// Reads `text` without the rules [`AudioGraphDef::validate`] checks (the editor opens a file
    /// that breaks one so it can be repaired). The version is peeked first (ADR-8553): a newer or
    /// older version is refused whatever the rest of the text holds. Unknown fields are refused,
    /// and the error names the field.
    ///
    /// # Errors
    ///
    /// [`DspGraphError::TextTooLarge`], [`DspGraphError::NewerFormat`],
    /// [`DspGraphError::UnsupportedVersion`], [`DspGraphError::UnknownField`],
    /// [`DspGraphError::ParamNotLive`] or [`DspGraphError::Parse`].
    pub fn parse_unchecked(text: &str) -> Result<Self, DspGraphError> {
        if text.len() > MAX_DSP_GRAPH_TEXT_BYTES {
            return Err(DspGraphError::TextTooLarge {
                bytes: text.len(),
                max: MAX_DSP_GRAPH_TEXT_BYTES,
            });
        }
        // A peek that fails (not a map, no version) falls through to the typed parse, whose error
        // is the precise one.
        if let Ok(found) = regia_core::version::peek_ron_version(text) {
            version_check(found)?;
        }
        let def: Self = ron::from_str(text).map_err(|e| parse_error(&e))?;
        version_check(def.format_version)?;
        Ok(def)
    }

    /// Reads and validates `text` (the rules that need no bus tree or patch set; see
    /// [`AudioGraphDef::validate_targets`] for those).
    ///
    /// # Errors
    ///
    /// The errors of [`AudioGraphDef::parse_unchecked`], and [`DspGraphError::Invalid`] with every
    /// issue [`AudioGraphDef::validate`] finds.
    pub fn from_ron(text: &str) -> Result<Self, DspGraphError> {
        let def = Self::parse_unchecked(text)?;
        let issues = def.validate();
        if issues.is_empty() {
            Ok(def)
        } else {
            Err(DspGraphError::Invalid(issues))
        }
    }

    /// The canonical text (pretty RON, LF line ends). [`AudioGraphDef::from_ron`] of it returns an
    /// equal document, and writing that again gives the same bytes.
    ///
    /// # Errors
    ///
    /// [`DspGraphError::Write`] when the serializer fails.
    pub fn to_ron(&self) -> Result<String, DspGraphError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| DspGraphError::Write(e.to_string()))
    }

    /// Every rule that needs nothing but the document, in one pass (spec 130 § 9): the version,
    /// `tick_hz`, the caps, modulator names (valid and unique) and kinds (exactly one, every number
    /// finite and in range), every modulation's `from`, amount and curve, target names not blank,
    /// and finite layout positions. Empty when the document is valid.
    #[must_use]
    pub fn validate(&self) -> Vec<DspGraphIssue> {
        let mut issues = Vec::new();
        if let Err(e) = version_check(self.format_version) {
            issues.push(DspGraphIssue::new(e.code(), e.to_string()));
        }
        if !(MIN_TICK_HZ..=MAX_TICK_HZ).contains(&self.tick_hz) {
            issues.push(DspGraphIssue::new(
                codes::BAD_VALUE,
                format!(
                    "tick_hz {} is outside {MIN_TICK_HZ}..={MAX_TICK_HZ}",
                    self.tick_hz
                ),
            ));
        }
        if self.modulators.len() > MAX_MODULATORS {
            issues.push(DspGraphIssue::new(
                codes::TOO_MANY_MODULATORS,
                format!("{} modulators; at most {MAX_MODULATORS}", self.modulators.len()),
            ));
        }
        if self.modulations.len() > MAX_MODULATIONS {
            issues.push(DspGraphIssue::new(
                codes::TOO_MANY_MODULATIONS,
                format!(
                    "{} modulations; at most {MAX_MODULATIONS}",
                    self.modulations.len()
                ),
            ));
        }
        let mut seen = BTreeSet::new();
        for modulator in &self.modulators {
            self.check_modulator(modulator, &mut seen, &mut issues);
        }
        for (index, modulation) in self.modulations.iter().enumerate() {
            self.check_modulation(index, modulation, &mut issues);
        }
        check_layout(&self.layout, &mut issues);
        issues
    }

    fn check_modulator<'a>(
        &self,
        modulator: &'a ModulatorDef,
        seen: &mut BTreeSet<&'a str>,
        issues: &mut Vec<DspGraphIssue>,
    ) {
        let name = modulator.name.as_str();
        if let Some(why) = name_problem(name) {
            issues.push(
                DspGraphIssue::new(codes::BAD_NAME, format!("modulator name {name:?} {why}"))
                    .on_modulator(name),
            );
        } else if !seen.insert(name) {
            issues.push(
                DspGraphIssue::new(codes::BAD_NAME, format!("modulator name {name:?} is used twice"))
                    .on_modulator(name),
            );
        }
        let kinds = modulator.kinds();
        if kinds.len() != 1 {
            let message = if kinds.is_empty() {
                format!(
                    "modulator {name:?} has no kind (set one of constant, lfo, random, bus_meter, patch_param, game_param)"
                )
            } else {
                format!(
                    "modulator {name:?} has {} kinds ({}); set exactly one",
                    kinds.len(),
                    kinds.join(", ")
                )
            };
            issues.push(DspGraphIssue::new(codes::BAD_VALUE, message).on_modulator(name));
        }
        let mut bad = |what: String| {
            issues.push(
                DspGraphIssue::new(codes::BAD_VALUE, format!("modulator {name:?}: {what}"))
                    .on_modulator(name),
            );
        };
        if let Some(c) = &modulator.constant
            && !c.value.is_finite()
        {
            bad(format!("constant value {} is not finite", c.value));
        }
        if let Some(lfo) = &modulator.lfo {
            if !rate_ok(lfo.rate_hz) {
                bad(format!(
                    "lfo rate_hz {} is outside 0 < r <= {MAX_RATE_HZ}",
                    lfo.rate_hz
                ));
            }
            if !(0.0..=1.0).contains(&lfo.phase) {
                bad(format!("lfo phase {} is outside 0..=1", lfo.phase));
            }
        }
        if let Some(random) = &modulator.random
            && !rate_ok(random.rate_hz)
        {
            bad(format!(
                "random rate_hz {} is outside 0 < r <= {MAX_RATE_HZ}",
                random.rate_hz
            ));
        }
        if let Some(meter) = &modulator.bus_meter {
            for (field, secs) in [
                ("attack_secs", meter.attack_secs),
                ("release_secs", meter.release_secs),
            ] {
                if !(0.0..=MAX_FOLLOWER_SECS).contains(&secs) {
                    bad(format!(
                        "bus_meter {field} {secs} is outside 0..={MAX_FOLLOWER_SECS}"
                    ));
                }
            }
        }
        let mut blank = |field: &str, value: &str| {
            if value.trim().is_empty() {
                issues.push(
                    DspGraphIssue::new(codes::BAD_NAME, format!("modulator {name:?}: {field} is blank"))
                        .on_modulator(name),
                );
            }
        };
        if let Some(meter) = &modulator.bus_meter {
            blank("bus_meter bus", &meter.bus);
        }
        if let Some(p) = &modulator.patch_param {
            blank("patch_param patch", &p.patch);
            blank("patch_param parameter", &p.parameter);
        }
        if let Some(g) = &modulator.game_param
            && let Some(why) = name_problem(&g.name)
        {
            issues.push(
                DspGraphIssue::new(
                    codes::BAD_NAME,
                    format!("modulator {name:?}: game_param name {:?} {why}", g.name),
                )
                .on_modulator(name),
            );
        }
    }

    fn check_modulation(&self, index: usize, modulation: &ModulationDef, issues: &mut Vec<DspGraphIssue>) {
        let target = &modulation.target;
        let at = format!("modulation {index} ({})", target.label());
        let from = modulation.from.as_str();
        if !self.modulators.iter().any(|m| m.name == from) {
            issues.push(
                DspGraphIssue::new(
                    codes::UNKNOWN_MODULATOR,
                    format!("{at}: from {from:?} names no modulator"),
                )
                .on_modulator(from)
                .on_target(target),
            );
        }
        if !modulation.amount.is_finite() {
            issues.push(
                DspGraphIssue::new(
                    codes::BAD_VALUE,
                    format!("{at}: amount {} is not finite", modulation.amount),
                )
                .on_target(target),
            );
        }
        let names: Vec<(&str, &str)> = match target {
            DspTarget::BusVolume { bus } | DspTarget::BusFilterCutoff { bus } => vec![("bus", bus.as_str())],
            DspTarget::SendLevel { bus, send } => vec![("bus", bus.as_str()), ("send", send.as_str())],
            DspTarget::PatchParameter { patch, parameter } => {
                vec![("patch", patch.as_str()), ("parameter", parameter.as_str())]
            }
        };
        for (field, value) in names {
            if value.trim().is_empty() {
                issues.push(
                    DspGraphIssue::new(codes::BAD_NAME, format!("{at}: target {field} is blank"))
                        .on_target(target),
                );
            }
        }
        if let Some(curve) = &modulation.curve {
            if curve.len() < MIN_CURVE_POINTS {
                issues.push(
                    DspGraphIssue::new(
                        codes::BAD_VALUE,
                        format!(
                            "{at}: curve has {} points; at least {MIN_CURVE_POINTS}",
                            curve.len()
                        ),
                    )
                    .on_target(target),
                );
            }
            if curve.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
                issues.push(
                    DspGraphIssue::new(
                        codes::BAD_VALUE,
                        format!("{at}: curve has a point that is not finite"),
                    )
                    .on_target(target),
                );
            } else if curve.windows(2).any(|w| w[1].0 <= w[0].0) {
                issues.push(
                    DspGraphIssue::new(
                        codes::CURVE_NOT_SORTED,
                        format!("{at}: curve x values do not strictly increase"),
                    )
                    .on_target(target),
                );
            }
        }
    }

    /// The rules that need the project (spec 130 § 9): every target and bus-meter or
    /// patch-parameter source names a bus, send route, patch and parameter that exist in
    /// `targets`. A patch that is not spawned still validates against its file. Empty when every
    /// name resolves.
    #[must_use]
    pub fn validate_targets(&self, targets: &DspGraphTargets) -> Vec<DspGraphIssue> {
        let mut issues = Vec::new();
        for modulator in &self.modulators {
            let name = modulator.name.as_str();
            if let Some(meter) = &modulator.bus_meter
                && !targets.buses.contains_key(&meter.bus)
            {
                issues.push(
                    DspGraphIssue::new(
                        codes::UNKNOWN_BUS,
                        format!(
                            "modulator {name:?}: bus_meter bus {:?} is not in the bus tree",
                            meter.bus
                        ),
                    )
                    .on_modulator(name),
                );
            }
            if let Some(p) = &modulator.patch_param
                && let Some(issue) =
                    targets.patch_issue(&p.patch, &p.parameter, &format!("modulator {name:?}"))
            {
                issues.push(issue.on_modulator(name));
            }
        }
        for (index, modulation) in self.modulations.iter().enumerate() {
            let target = &modulation.target;
            let at = format!("modulation {index} ({})", target.label());
            let issue = match target {
                DspTarget::BusVolume { bus } | DspTarget::BusFilterCutoff { bus } => {
                    targets.bus_issue(bus, &at)
                }
                DspTarget::SendLevel { bus, send } => targets.bus_issue(bus, &at).or_else(|| {
                    let routes = targets.buses.get(bus)?;
                    (!routes.contains(send)).then(|| {
                        DspGraphIssue::new(
                            codes::UNKNOWN_SEND,
                            format!("{at}: bus {bus:?} has no send to {send:?}"),
                        )
                    })
                }),
                DspTarget::PatchParameter { patch, parameter } => targets.patch_issue(patch, parameter, &at),
            };
            if let Some(issue) = issue {
                issues.push(issue.on_target(target));
            }
        }
        issues
    }
}

/// Why `name` is not a valid modulator or game-parameter name, or `None`.
fn name_problem(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        Some("is blank".to_owned())
    } else if name.len() > MAX_NAME_BYTES {
        Some(format!("is {} bytes; at most {MAX_NAME_BYTES}", name.len()))
    } else if name.chars().any(char::is_control) {
        Some("holds a control character".to_owned())
    } else {
        None
    }
}

fn rate_ok(rate: f32) -> bool {
    rate.is_finite() && rate > 0.0 && rate <= MAX_RATE_HZ
}

fn check_layout(layout: &DspGraphLayout, issues: &mut Vec<DspGraphIssue>) {
    let finite = |p: &LayoutPos| p.x.is_finite() && p.y.is_finite();
    let mut bad = |what: String| issues.push(DspGraphIssue::new(codes::BAD_VALUE, format!("layout: {what}")));
    for (key, pos) in &layout.nodes {
        if !finite(pos) {
            bad(format!("node {key:?} position is not finite"));
        }
    }
    for (index, (pos, _)) in layout.notes.iter().enumerate() {
        if !finite(pos) {
            bad(format!("note {index} position is not finite"));
        }
    }
    for (patch, nodes) in &layout.patches {
        for (key, pos) in nodes {
            if !finite(pos) {
                bad(format!("patch {patch:?} node {key:?} position is not finite"));
            }
        }
    }
}

/// What a document's names resolve against (spec 130 § 9): the bus tree's buses with their send
/// routes, and the project's patches with their parameters. The editor builds it from
/// `config/audio.ron` ([`DspGraphTargets::from_bus_layout`]) and the patch files
/// ([`DspGraphTargets::add_patch`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DspGraphTargets {
    /// Bus (and send bus) name → the send buses its routes feed.
    pub buses: BTreeMap<String, BTreeSet<String>>,
    /// Patch asset name → its parameter names.
    pub patches: BTreeMap<String, BTreeSet<String>>,
}

impl DspGraphTargets {
    /// The buses and send routes of a bus tree; send buses are buses with no routes.
    #[must_use]
    pub fn from_bus_layout(layout: &crate::BusLayout) -> Self {
        let mut buses = BTreeMap::new();
        for bus in &layout.buses {
            buses.insert(
                bus.name.clone(),
                bus.sends.iter().map(|s| s.bus.clone()).collect::<BTreeSet<_>>(),
            );
        }
        for send_bus in &layout.send_buses {
            buses.entry(send_bus.name.clone()).or_default();
        }
        Self {
            buses,
            patches: BTreeMap::new(),
        }
    }

    /// Adds the patch `name` (its asset name, `audio/rover`) with the parameters `def` declares.
    pub fn add_patch(&mut self, name: impl Into<String>, def: &crate::AudioPatchDef) {
        self.patches.insert(
            name.into(),
            def.parameters.iter().map(|p| p.name.clone()).collect(),
        );
    }

    fn bus_issue(&self, bus: &str, at: &str) -> Option<DspGraphIssue> {
        (!self.buses.contains_key(bus)).then(|| {
            DspGraphIssue::new(
                codes::UNKNOWN_BUS,
                format!("{at}: bus {bus:?} is not in the bus tree"),
            )
        })
    }

    fn patch_issue(&self, patch: &str, parameter: &str, at: &str) -> Option<DspGraphIssue> {
        match self.patches.get(patch) {
            None => Some(DspGraphIssue::new(
                codes::UNKNOWN_PATCH,
                format!("{at}: patch {patch:?} is not in the project"),
            )),
            Some(params) if !params.contains(parameter) => Some(DspGraphIssue::new(
                codes::UNKNOWN_PARAM,
                format!("{at}: patch {patch:?} has no parameter {parameter:?}"),
            )),
            Some(_) => None,
        }
    }
}

/// The `dsp-graph` migration chain. Empty: version 1 is the first published shape.
#[must_use]
pub fn dsp_graph_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Serde field-list fingerprint of `dsp-graph` (hashed by `cargo xtask check-formats`): the fields
/// of every struct, the spellings and payload shapes of the enums, the view strings and the tuple
/// shapes of curve points and notes.
#[must_use]
pub fn dsp_graph_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<AudioGraphDef>(),
        serde_field_names::<ModulatorDef>(),
        serde_field_names::<ConstantDef>(),
        serde_field_names::<LfoDef>(),
        serde_field_names::<RandomDef>(),
        serde_field_names::<BusMeterDef>(),
        serde_field_names::<PatchParamSourceDef>(),
        serde_field_names::<GameParamDef>(),
        serde_field_names::<ModulationDef>(),
        serde_field_names::<DspGraphLayout>(),
        serde_field_names::<LayoutPos>(),
        serde_variant_names::<LfoShape>(),
        serde_variant_names::<MeterFigure>(),
        serde_variant_names::<DspTarget>(),
        serde_variant_shapes::<DspTarget>(),
        DspGraphView::NAMES.iter().map(|s| format!("view:{s}")).collect(),
        vec![
            "curve:(f32,f32)".to_owned(),
            "notes:(LayoutPos,String)".to_owned(),
        ],
    ])
}

/// The `dsp-graph` migrator: a file at [`DSP_GRAPH_FORMAT_VERSION`] is returned unchanged; any
/// other version is refused. Future versions chain their rewrites here (`docs/specs/12` § 4a).
///
/// # Errors
///
/// [`DspGraphError::TextTooLarge`], [`DspGraphError::Parse`] (no readable version),
/// [`DspGraphError::NewerFormat`] or [`DspGraphError::UnsupportedVersion`].
pub fn migrate_dsp_graph_ron(text: &str) -> Result<String, DspGraphError> {
    if text.len() > MAX_DSP_GRAPH_TEXT_BYTES {
        return Err(DspGraphError::TextTooLarge {
            bytes: text.len(),
            max: MAX_DSP_GRAPH_TEXT_BYTES,
        });
    }
    let found = regia_core::version::peek_ron_version(text).map_err(DspGraphError::Parse)?;
    version_check(found)?;
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests;
