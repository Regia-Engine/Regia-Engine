// SPDX-License-Identifier: MPL-2.0
//! The DSP graph's modulation runtime (`docs/specs/130-audio-dsp-graph.md` § 3 and § 6,
//! ADR-10313, ADR-10768): [`DspGraphPlugin`] loads `config/audio_graph.ron` and the `DspSync`
//! system ([`dsp_sync`]) advances its modulators on game time, evaluates the combination law per
//! target at most `tick_hz` times per second and writes the mixer's existing tween handles (bus
//! volume, bus filter cutoffs, send levels) and patch parameter targets.
//!
//! The document format is [`crate::dsp_graph`]; this module only evaluates it. The game reaches
//! it through [`crate::Audio::dsp_set`], [`crate::Audio::dsp_state`] and
//! [`crate::Audio::dsp_reload`].
//!
//! Rules this module keeps (spec 130 § 3):
//!
//! - It adds no audio-thread code: every write is a short tween on a handle the mixer already
//!   has, so the audio thread only interpolates. The game-thread step allocates nothing after the
//!   document is compiled (pinned by `tests/dsp_runtime_alloc.rs`).
//! - A project without the file mixes bit for bit as before: the step returns before opening its
//!   span (pinned by `tests/dsp_runtime.rs`).
//! - Modulators are a function of game time: the `Update` delta, held while the game is paused,
//!   continuous across an output suspend and across a hot reload of the file.
//! - A target with no enabled modulation is never written; a modulated value lies between the
//!   base and `base + Σ`, so the clamp never moves a game-set level. Non-finite sums are replaced
//!   by the base and counted (`dsp_rejected_values`).

pub mod compile;
pub mod eval;

use std::path::{Path, PathBuf};

use regia_app::{App, Plugin, PostUpdate, PostUpdateSet};
use regia_ecs::prelude::*;
use serde::Serialize;

use crate::audio::Audio;
use crate::bus::{MAX_BUS_DB, MUTE_DB};
use crate::dsp_graph::{
    AudioGraphDef, DSP_GRAPH_PATH, DspGraphError, DspGraphTargets, DspTarget, LfoShape, MeterFigure,
    ModulatorSource, codes,
};

/// Error codes the runtime adds to [`crate::dsp_graph::codes`] (lowercase ascii, digits and `_`;
/// documented in `book/agents/dsp-graph.md`).
pub mod runtime_codes {
    /// The file exists but could not be read.
    pub const IO_FAILED: &str = "dsp_io_failed";
}

/// Bus volume and send level writes slew over this long (`DECLICK_FADE`, ADR-544; spec 130 § 3
/// rule 4).
pub const DSP_WRITE_FADE: std::time::Duration = crate::instance::DECLICK_FADE;

/// What [`crate::Audio::dsp_reload`] found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DspLoad {
    /// No path is set, or no file is at it: the runtime is off and mixes as if it did not
    /// exist.
    NoFile,
    /// The document loaded and runs.
    Loaded {
        /// Modulators in the document.
        modulators: usize,
        /// Modulations in the document.
        modulations: usize,
    },
    /// The file exists but did not read or validate: the graph is off (ADR-5699 pattern; one
    /// warning names the reason).
    Off {
        /// One of [`crate::dsp_graph::codes`] or [`runtime_codes`].
        code: String,
        /// What is wrong, for people.
        message: String,
    },
}

/// Why [`crate::Audio::dsp_set`] refused a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DspSetError {
    /// No loaded `game_param` modulator has that name (`dsp_unknown_modulator`).
    UnknownModulator(String),
    /// The value is not finite (`dsp_bad_value`).
    BadValue(String),
}

impl DspSetError {
    /// The protocol code: `dsp_unknown_modulator` or `dsp_bad_value`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownModulator(_) => codes::UNKNOWN_MODULATOR,
            Self::BadValue(_) => codes::BAD_VALUE,
        }
    }
}

impl std::fmt::Display for DspSetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownModulator(name) => write!(f, "no game_param modulator named `{name}` is loaded"),
            Self::BadValue(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for DspSetError {}

/// The runtime's counters (`audio.dsp_state` → `counters`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DspCounters {
    /// Bus-tree rebuilds by `Audio::set_bus_layout` (spec 130 § 3 rule 2): the mixer's
    /// [`crate::Audio::bus_rebuild_count`], one per rebuild; level-only edits do not count.
    pub dsp_rebuilds_total: u64,
    /// Modulated values replaced or cut at the boundary: a non-finite sum (replaced by the base)
    /// or a bus/send/patch sum past its range (cut at the bound). Never a panic.
    pub dsp_rejected_values: u64,
    /// Targets that name a bus or send route the live bus tree no longer has (a hot reload of
    /// `config/audio.ron` removed it), as of the last DSP step.
    pub dropped: u64,
    /// Times the step opened its `audio.dsp_sync` span (0 without a loaded document).
    pub sync_runs: u64,
    /// Evaluation ticks (at most `tick_hz` per second of game time).
    pub evaluations: u64,
    /// Tween writes made by evaluation ticks.
    pub writes: u64,
    /// Writes made between evaluation ticks because the mixer moved a target's base (a snapshot,
    /// a fader, ducking), overwrote its volume, or rebuilt its tracks (a layout rebuild,
    /// an output resume or a mixdown swap).
    pub reapplies: u64,
    /// Writes the mixer refused (a handle that no longer exists).
    pub write_failures: u64,
}

/// One modulator's live value (`audio.dsp_state` → `modulators[]`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DspModulatorState {
    /// The modulator's name.
    pub name: String,
    /// `constant`, `lfo`, `random`, `bus_meter`, `patch_param` or `game_param`.
    pub kind: &'static str,
    /// The value at the last evaluation.
    pub value: f32,
}

/// One target's live values (`audio.dsp_state` → `targets[]`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DspTargetState {
    /// [`DspTarget::label`].
    pub target: String,
    /// The enabled modulations summed into it.
    pub modulations: usize,
    /// The base at the last write (fader/snapshot level, snapshot or authored cutoff, send
    /// level, or the parameter's game-set target); `None` before the first evaluation or while
    /// the target has nothing to write to.
    pub base: Option<f32>,
    /// `Σ amount · curve(modulator)` at the last evaluation.
    pub sum: f32,
    /// The value written (`None` when nothing was written).
    pub value: Option<f32>,
    /// The target names a bus or route the live bus tree does not have.
    pub dropped: bool,
}

/// The runtime snapshot `audio.dsp_state` returns ([`crate::Audio::dsp_state`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DspState {
    /// A document is loaded and runs.
    pub loaded: bool,
    /// The file the runtime reads (`config/audio_graph.ron` under the project root), if set.
    pub path: Option<String>,
    /// The last load's outcome.
    pub load: DspLoad,
    /// The loaded document's write cap, ticks per second (0 when none is loaded).
    pub tick_hz: u32,
    /// Seconds of game time the modulators have advanced.
    pub time_secs: f64,
    /// Every modulator, in document order.
    pub modulators: Vec<DspModulatorState>,
    /// Every modulated target, in order of its first modulation.
    pub targets: Vec<DspTargetState>,
    /// Values set with [`crate::Audio::dsp_set`] (and 0 for game parameters never set).
    pub game_params: Vec<(String, f32)>,
    /// The counters.
    pub counters: DspCounters,
    /// The runtime hash of the loaded document ([`compile::DspCompileReport::graph_hash`]; `None`
    /// when none is loaded). The editor's `editor.dsp_compile` reports the same hash for the
    /// document it saves (ADR-10788).
    pub graph_hash: Option<String>,
}

/// One compiled modulator.
#[derive(Debug)]
struct ModRun {
    name: String,
    kind: &'static str,
    source: Source,
    value: f32,
}

#[derive(Debug)]
enum Source {
    Constant(f32),
    Lfo {
        shape: LfoShape,
        rate_hz: f64,
        phase: f64,
    },
    Random {
        rate_hz: f64,
        seed: u64,
    },
    Meter {
        bus: String,
        figure: MeterFigure,
        attack: f32,
        release: f32,
        primed: bool,
    },
    PatchParam {
        patch: String,
        parameter: String,
    },
    Game {
        slot: usize,
    },
}

/// One compiled modulation.
#[derive(Debug)]
struct Route {
    modulator: usize,
    amount: f32,
    curve: Option<Vec<(f32, f32)>>,
}

/// A spawned patch a `patch_parameter` target writes: the base the game set and what the runtime
/// wrote last (to tell the game's own sets from ours).
#[derive(Clone, Copy, Debug)]
struct PatchInstance {
    id: u64,
    base: f32,
    written: f32,
    seen: bool,
}

/// One compiled target.
#[derive(Debug)]
struct TargetRun {
    target: DspTarget,
    label: String,
    /// Enabled routes, in declaration order.
    routes: Vec<Route>,
    base: Option<f32>,
    sum: f32,
    value: Option<f32>,
    dropped: bool,
    instances: Vec<PatchInstance>,
    /// Mixer write revision observed by the last bus-volume application.
    bus_revision: Option<u64>,
}

/// The compiled document.
#[derive(Debug)]
struct Compiled {
    tick_hz: u32,
    modulators: Vec<ModRun>,
    targets: Vec<TargetRun>,
    modulations: usize,
    /// Evaluate on the next step whatever the tick cap (a freshly installed document).
    force_eval: bool,
    /// The runtime hash of this compiled form ([`compile::compile_document`]).
    hash: u64,
}

/// The modulation runtime state the [`crate::Audio`] resource carries. Opaque: read it through
/// [`crate::Audio::dsp_state`].
#[derive(Debug)]
pub struct DspRuntime {
    path: Option<PathBuf>,
    graph: Option<Compiled>,
    load: DspLoad,
    /// The last reason a warning was logged for (one warning per reason).
    warned: Option<String>,
    game_params: Vec<(String, f32)>,
    time_secs: f64,
    pending_secs: f64,
    generation: Option<u64>,
    counters: DspCounters,
}

impl Default for DspRuntime {
    fn default() -> Self {
        Self {
            path: None,
            graph: None,
            load: DspLoad::NoFile,
            warned: None,
            game_params: Vec::new(),
            time_secs: 0.0,
            pending_secs: 0.0,
            generation: None,
            counters: DspCounters::default(),
        }
    }
}

impl DspRuntime {
    /// Whether a document is loaded.
    pub(crate) fn is_loaded(&self) -> bool {
        self.graph.is_some()
    }

    pub(crate) fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Notes a load outcome; an `Off` outcome warns once per distinct reason.
    pub(crate) fn note_load(&mut self, load: DspLoad) {
        if let DspLoad::Off { code, message } = &load {
            let reason = format!("{code}: {message}");
            if self.warned.as_deref() != Some(reason.as_str()) {
                tracing::warn!(target: "regia_audio", "config/audio_graph.ron: the DSP graph is off ({reason})");
                self.warned = Some(reason);
            }
        } else {
            self.warned = None;
        }
        self.load = load;
    }

    /// Compiles `def` (already validated). The game-parameter table is rebuilt for the names `def`
    /// reads; a value set before the reload is kept by name.
    fn compile(&mut self, def: &AudioGraphDef) -> Compiled {
        let previous = std::mem::take(&mut self.game_params);
        for m in &def.modulators {
            if let Some(g) = &m.game_param
                && !self.game_params.iter().any(|(n, _)| *n == g.name)
            {
                let value = previous
                    .iter()
                    .find(|(n, _)| *n == g.name)
                    .map_or(0.0, |(_, v)| *v);
                self.game_params.push((g.name.clone(), value));
            }
        }
        let mut modulators = Vec::with_capacity(def.modulators.len());
        for m in &def.modulators {
            let Some(source) = m.source() else {
                continue;
            };
            let kind = source.kind();
            let source = match source {
                ModulatorSource::Constant(c) => Source::Constant(c.value),
                ModulatorSource::Lfo(l) => Source::Lfo {
                    shape: l.shape,
                    rate_hz: f64::from(l.rate_hz),
                    phase: f64::from(l.phase),
                },
                ModulatorSource::Random(r) => Source::Random {
                    rate_hz: f64::from(r.rate_hz),
                    seed: r.seed,
                },
                ModulatorSource::BusMeter(b) => Source::Meter {
                    bus: b.bus,
                    figure: b.figure,
                    attack: b.attack_secs,
                    release: b.release_secs,
                    primed: false,
                },
                ModulatorSource::PatchParam(p) => Source::PatchParam {
                    patch: p.patch,
                    parameter: p.parameter,
                },
                ModulatorSource::GameParam(g) => {
                    let slot = match self.game_params.iter().position(|(n, _)| *n == g.name) {
                        Some(slot) => slot,
                        None => {
                            self.game_params.push((g.name, 0.0));
                            self.game_params.len() - 1
                        }
                    };
                    Source::Game { slot }
                }
            };
            let value = match &source {
                Source::Constant(v) => *v,
                Source::Game { slot } => self.game_params.get(*slot).map_or(0.0, |(_, v)| *v),
                _ => 0.0,
            };
            modulators.push(ModRun {
                name: m.name.clone(),
                kind,
                source,
                value,
            });
        }
        let mut targets: Vec<TargetRun> = Vec::new();
        for m in def.modulations.iter().filter(|m| m.enabled) {
            let Some(modulator) = modulators.iter().position(|r| r.name == m.from) else {
                continue;
            };
            let route = Route {
                modulator,
                amount: m.amount,
                curve: m.curve.clone(),
            };
            match targets.iter_mut().find(|t| t.target == m.target) {
                Some(t) => t.routes.push(route),
                None => targets.push(TargetRun {
                    label: m.target.label(),
                    target: m.target.clone(),
                    routes: vec![route],
                    base: None,
                    sum: 0.0,
                    value: None,
                    dropped: false,
                    instances: Vec::with_capacity(4),
                    bus_revision: None,
                }),
            }
        }
        let mut compiled = Compiled {
            tick_hz: def
                .tick_hz
                .clamp(crate::dsp_graph::MIN_TICK_HZ, crate::dsp_graph::MAX_TICK_HZ),
            modulators,
            targets,
            modulations: def.modulations.len(),
            force_eval: true,
            hash: 0,
        };
        compiled.hash = compiled_hash(&compiled, &self.game_params);
        compiled
    }

    /// Installs `def` (validated) in place of the current document. Targets of the old document
    /// that the new one does not modulate are restored to their base on `audio`.
    pub(crate) fn install(&mut self, audio: &mut Audio, def: &AudioGraphDef) {
        let compiled = self.compile(def);
        if let Some(old) = self.graph.take() {
            restore_targets(audio, &old, Some(&compiled));
        }
        self.graph = Some(compiled);
        self.pending_secs = 0.0;
    }

    /// Makes the next step evaluate and write every target whatever the tick cap (a runtime put
    /// back on rebuilt bus tracks, `Audio::dsp_restore`).
    pub(crate) fn force_next_eval(&mut self) {
        if let Some(graph) = self.graph.as_mut() {
            graph.force_eval = true;
        }
    }

    /// Turns the graph off, restoring every target it wrote.
    pub(crate) fn uninstall(&mut self, audio: &mut Audio) {
        if let Some(old) = self.graph.take() {
            restore_targets(audio, &old, None);
        }
    }

    pub(crate) fn set_game_param(&mut self, name: &str, value: f32) -> Result<(), DspSetError> {
        if !value.is_finite() {
            return Err(DspSetError::BadValue(format!(
                "`{name}`: a game parameter value must be finite"
            )));
        }
        // Resolve a modulator's own name first. An alias is accepted only when no
        // modulator owns that name, and only for a parameter used by this document.
        let slot = self.graph.as_ref().and_then(|graph| {
            if let Some(modulator) = graph.modulators.iter().find(|m| m.name == name) {
                return match modulator.source {
                    Source::Game { slot } => Some(slot),
                    _ => None,
                };
            }
            graph.modulators.iter().find_map(|m| match m.source {
                Source::Game { slot } if self.game_params.get(slot).is_some_and(|(n, _)| n == name) => {
                    Some(slot)
                }
                _ => None,
            })
        });
        let Some(entry) = slot.and_then(|slot| self.game_params.get_mut(slot)) else {
            return Err(DspSetError::UnknownModulator(name.to_string()));
        };
        entry.1 = value;
        Ok(())
    }

    /// The `DspSync` step: advance game time, evaluate at most `tick_hz` times a second, write.
    pub(crate) fn step(&mut self, audio: &mut Audio, dt: f64) {
        let Some(graph) = self.graph.as_mut() else {
            return;
        };
        let _span = tracing::debug_span!(target: "regia_audio", "audio.dsp_sync").entered();
        self.counters.sync_runs += 1;
        self.counters.dsp_rebuilds_total = audio.bus_rebuild_count();
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        self.time_secs += dt;
        self.pending_secs += dt;
        if audio.output_suspended() && !audio.mixdown_active() {
            // Modulators keep their game time; the writes resume with the output. The output
            // generation is read after the resume, so the rebuilt tracks are written at once.
            return;
        }
        let generation = audio.output_generation();
        let rebuilt = self.generation.is_some_and(|g| g != generation);
        self.generation = Some(generation);
        let period = 1.0 / f64::from(graph.tick_hz.max(1));
        let due = graph.force_eval || (dt > 0.0 && self.pending_secs >= period * (1.0 - 1e-9));
        if !due {
            reapply(audio, graph, rebuilt, &mut self.counters);
            return;
        }
        graph.force_eval = false;
        let step_secs = std::mem::take(&mut self.pending_secs);
        self.counters.evaluations += 1;
        // Modulators, in document order.
        let t = self.time_secs;
        for m in &mut graph.modulators {
            m.value = match &mut m.source {
                Source::Constant(v) => *v,
                Source::Lfo {
                    shape,
                    rate_hz,
                    phase,
                } => eval::lfo_value(*shape, *phase + *rate_hz * t),
                Source::Random { rate_hz, seed } => {
                    let step = (*rate_hz * t).floor().max(0.0) as u64;
                    eval::random_step_value(*seed, step)
                }
                Source::Meter {
                    bus,
                    figure,
                    attack,
                    release,
                    primed,
                } => match audio.dsp_meter(bus, *figure) {
                    Some(x) if !*primed => {
                        *primed = true;
                        x
                    }
                    Some(x) => eval::follow(m.value, x, step_secs, *attack, *release),
                    None => m.value,
                },
                Source::PatchParam { patch, parameter } => {
                    audio.dsp_patch_value(patch, parameter).unwrap_or(m.value)
                }
                Source::Game { slot } => self.game_params.get(*slot).map_or(0.0, |(_, v)| *v),
            };
        }
        // Targets: the law, in declaration order of their modulations.
        let mut dropped = 0;
        for target in &mut graph.targets {
            let mut sum = 0.0f32;
            for route in &target.routes {
                let x = graph.modulators.get(route.modulator).map_or(0.0, |m| m.value);
                sum += route.amount * eval::apply_curve(route.curve.as_deref(), x);
            }
            target.sum = sum;
            write_target(audio, target, &mut self.counters, false);
            if target.dropped {
                dropped += 1;
            }
        }
        self.counters.dropped = dropped;
    }

    /// The snapshot `audio.dsp_state` returns.
    pub(crate) fn state(&self, rebuilds: u64) -> DspState {
        let mut counters = self.counters;
        counters.dsp_rebuilds_total = rebuilds;
        let graph = self.graph.as_ref();
        DspState {
            loaded: graph.is_some(),
            path: self.path.as_ref().map(|p| p.display().to_string()),
            load: self.load.clone(),
            tick_hz: graph.map_or(0, |g| g.tick_hz),
            time_secs: self.time_secs,
            modulators: graph
                .map(|g| {
                    g.modulators
                        .iter()
                        .map(|m| DspModulatorState {
                            name: m.name.clone(),
                            kind: m.kind,
                            value: m.value,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            targets: graph
                .map(|g| {
                    g.targets
                        .iter()
                        .map(|t| DspTargetState {
                            target: t.label.clone(),
                            modulations: t.routes.len(),
                            base: t.base,
                            sum: t.sum,
                            value: t.value,
                            dropped: t.dropped,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            game_params: self.game_params.clone(),
            counters,
            graph_hash: graph.map(|g| compile::hash_hex(g.hash)),
        }
    }

    /// Modulators and modulations of the loaded document.
    pub(crate) fn sizes(&self) -> Option<(usize, usize)> {
        self.graph.as_ref().map(|g| (g.modulators.len(), g.modulations))
    }
}

/// Writes `target` from its current `sum` and a freshly read base. `reapply` marks a write made
/// between evaluation ticks.
fn write_target(audio: &mut Audio, target: &mut TargetRun, counters: &mut DspCounters, reapply: bool) {
    let sum = target.sum;
    let tally = |counters: &mut DspCounters, ok: bool| {
        if reapply {
            counters.reapplies += 1;
        } else {
            counters.writes += 1;
        }
        if !ok {
            counters.write_failures += 1;
        }
    };
    match &target.target {
        DspTarget::BusVolume { bus } => {
            let Some(level) = audio.dsp_bus_level(bus) else {
                target.dropped = true;
                target.base = None;
                target.value = None;
                return;
            };
            target.dropped = false;
            target.bus_revision = Some(level.revision);
            if level.muted {
                // The mute floor is not a base for the modulation law. Keep the held sum.
                target.base = None;
                target.value = None;
                return;
            }
            target.base = Some(level.db);
            let c = eval::combine(level.db, sum, MUTE_DB, MAX_BUS_DB);
            if c.rejected {
                counters.dsp_rejected_values += 1;
            }
            target.value = Some(c.value);
            let ok = audio.dsp_write_bus_volume(bus, c.value);
            tally(counters, ok);
        }
        DspTarget::BusFilterCutoff { bus } => {
            if !audio.dsp_bus_exists(bus) {
                target.dropped = true;
                target.base = None;
                target.value = None;
                return;
            }
            target.dropped = false;
            let Some(base) = audio.dsp_filter_base(bus) else {
                // The bus has no low- or high-pass: nothing to write.
                target.base = None;
                target.value = None;
                return;
            };
            target.base = Some(base);
            let c = eval::combine_filter(base, sum);
            if c.rejected {
                counters.dsp_rejected_values += 1;
            }
            target.value = Some(c.value);
            let ok = audio.dsp_write_filter(bus, c.value);
            tally(counters, ok);
        }
        DspTarget::SendLevel { bus, send } => {
            let Some(base) = audio.dsp_send_base(bus, send) else {
                target.dropped = true;
                target.base = None;
                target.value = None;
                return;
            };
            target.dropped = false;
            target.base = Some(base);
            let c = eval::combine(base, sum, MUTE_DB, MAX_BUS_DB);
            if c.rejected {
                counters.dsp_rejected_values += 1;
            }
            target.value = Some(c.value);
            let ok = audio.dsp_write_send(bus, send, c.value);
            tally(counters, ok);
        }
        DspTarget::PatchParameter { patch, parameter } => {
            if reapply {
                return;
            }
            target.dropped = false;
            for inst in &mut target.instances {
                inst.seen = false;
            }
            let instances = &mut target.instances;
            let mut last: Option<(f32, f32)> = None;
            let mut rejected = 0u64;
            let mut writes = 0u64;
            audio.dsp_patch_targets(patch, parameter, |id, current, min, max| {
                let inst = match instances.iter_mut().position(|i| i.id == id) {
                    Some(i) => &mut instances[i],
                    None => {
                        instances.push(PatchInstance {
                            id,
                            base: current,
                            written: f32::NAN,
                            seen: false,
                        });
                        let last = instances.len() - 1;
                        &mut instances[last]
                    }
                };
                inst.seen = true;
                // A target that is not what the runtime wrote last was set by the game: the new base.
                if current.to_bits() != inst.written.to_bits() {
                    inst.base = current;
                }
                let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
                let c = eval::combine(inst.base, sum, lo, hi);
                if c.rejected {
                    rejected += 1;
                }
                inst.written = c.value;
                last = Some((inst.base, c.value));
                writes += 1;
                Some(c.value)
            });
            target.instances.retain(|i| i.seen);
            counters.dsp_rejected_values += rejected;
            counters.writes += writes;
            target.base = last.map(|(b, _)| b);
            target.value = last.map(|(_, v)| v);
        }
    }
}

/// Between evaluation ticks: rewrites every bus, filter and send target whose base the mixer moved
/// (or every one, after a rebuild or resume replaced the tracks) with the held sum.
fn reapply(audio: &mut Audio, graph: &mut Compiled, rebuilt: bool, counters: &mut DspCounters) {
    for target in &mut graph.targets {
        let mixer_wrote = match &target.target {
            DspTarget::BusVolume { bus } => audio
                .dsp_bus_level(bus)
                .is_some_and(|level| target.bus_revision != Some(level.revision)),
            _ => false,
        };
        let base_now = match &target.target {
            DspTarget::BusVolume { bus } => audio.dsp_bus_level(bus).filter(|l| !l.muted).map(|l| l.db),
            DspTarget::BusFilterCutoff { bus } => audio.dsp_filter_base(bus),
            DspTarget::SendLevel { bus, send } => audio.dsp_send_base(bus, send),
            DspTarget::PatchParameter { .. } => continue,
        };
        let moved = match (base_now, target.base) {
            (Some(now), Some(was)) => now.to_bits() != was.to_bits(),
            (None, None) => false,
            _ => true,
        };
        if rebuilt || moved || mixer_wrote {
            write_target(audio, target, counters, true);
        }
    }
    counters.dropped = graph.targets.iter().filter(|target| target.dropped).count() as u64;
}

/// Writes every target of `old` back to its base, except the ones `keep` also modulates.
fn restore_targets(audio: &mut Audio, old: &Compiled, keep: Option<&Compiled>) {
    for target in &old.targets {
        if keep.is_some_and(|k| k.targets.iter().any(|t| t.target == target.target)) {
            continue;
        }
        if target.value.is_none() {
            continue;
        }
        match &target.target {
            DspTarget::BusVolume { bus } => {
                if let Some(level) = audio.dsp_bus_level(bus)
                    && !level.muted
                {
                    let _ = audio.dsp_write_bus_volume(bus, level.db);
                }
            }
            DspTarget::BusFilterCutoff { bus } => {
                if let Some(base) = audio.dsp_filter_base(bus) {
                    let _ = audio.dsp_write_filter(bus, base);
                }
            }
            DspTarget::SendLevel { bus, send } => {
                if let Some(base) = audio.dsp_send_base(bus, send) {
                    let _ = audio.dsp_write_send(bus, send, base);
                }
            }
            DspTarget::PatchParameter { patch, parameter } => {
                let instances = &target.instances;
                audio.dsp_patch_targets(patch, parameter, |id, current, _, _| {
                    instances
                        .iter()
                        .find(|i| i.id == id && current.to_bits() == i.written.to_bits())
                        .map(|i| i.base)
                });
            }
        }
    }
}

/// The runtime hash of a compiled document (ADR-10788): FNV-1a 64 over `tick_hz`, each
/// modulator's name, kind and source fields (a game parameter by its name, not its slot), and each
/// target's label with its enabled routes (source modulator index, amount, curve points) in order.
fn compiled_hash(c: &Compiled, game_params: &[(String, f32)]) -> u64 {
    let mut h = compile::Fnv64::new();
    h.str("dsp-graph-runtime/1");
    h.u64(u64::from(c.tick_hz));
    h.u64(c.modulators.len() as u64);
    for m in &c.modulators {
        h.str(&m.name);
        h.str(m.kind);
        match &m.source {
            Source::Constant(v) => h.f32(*v),
            Source::Lfo {
                shape,
                rate_hz,
                phase,
            } => {
                h.str(&format!("{shape:?}"));
                h.f64(*rate_hz);
                h.f64(*phase);
            }
            Source::Random { rate_hz, seed } => {
                h.f64(*rate_hz);
                h.u64(*seed);
            }
            Source::Meter {
                bus,
                figure,
                attack,
                release,
                ..
            } => {
                h.str(bus);
                h.str(&format!("{figure:?}"));
                h.f32(*attack);
                h.f32(*release);
            }
            Source::PatchParam { patch, parameter } => {
                h.str(patch);
                h.str(parameter);
            }
            Source::Game { slot } => h.str(game_params.get(*slot).map_or("", |(n, _)| n.as_str())),
        }
    }
    h.u64(c.targets.len() as u64);
    for t in &c.targets {
        h.str(&t.label);
        h.u64(t.routes.len() as u64);
        for r in &t.routes {
            h.u64(r.modulator as u64);
            h.f32(r.amount);
            match &r.curve {
                None => h.u64(0),
                Some(points) => {
                    h.u64(points.len() as u64 + 1);
                    for (x, y) in points {
                        h.f32(*x);
                        h.f32(*y);
                    }
                }
            }
        }
    }
    h.finish()
}

/// Reads and validates the document at `path` against the live bus tree. Patch targets are not
/// checked here (a patch validates against its own file in the editor; a patch that is not
/// spawned is idle at runtime).
pub(crate) fn read_document(
    path: &Path,
    targets: &DspGraphTargets,
) -> Result<Option<AudioGraphDef>, DspLoad> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path).map_err(|error| DspLoad::Off {
        code: runtime_codes::IO_FAILED.to_string(),
        message: format!("{}: {error}", path.display()),
    })?;
    let def = AudioGraphDef::from_ron(&text).map_err(|error| off(&error))?;
    check_targets(&def, targets).map(Some)
}

/// `def` when its bus and send targets resolve against `targets`; the graph-off outcome otherwise.
pub(crate) fn check_targets(
    def: &AudioGraphDef,
    targets: &DspGraphTargets,
) -> Result<AudioGraphDef, DspLoad> {
    let issues: Vec<_> = def
        .validate_targets(targets)
        .into_iter()
        .filter(|i| i.code != codes::UNKNOWN_PATCH && i.code != codes::UNKNOWN_PARAM)
        .collect();
    match issues.first() {
        None => Ok(def.clone()),
        Some(first) => Err(DspLoad::Off {
            code: first.code.to_string(),
            message: issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        }),
    }
}

/// The graph-off outcome for a reader error.
pub(crate) fn off(error: &DspGraphError) -> DspLoad {
    DspLoad::Off {
        code: error.code().to_string(),
        message: error.to_string(),
    }
}

/// The project file `DspGraphPlugin` loads: set into [`crate::Audio`] on the first `DspSync`.
#[derive(Resource, Clone, Debug)]
pub struct DspGraphSource {
    /// `config/audio_graph.ron` under the project root.
    pub path: PathBuf,
    /// Whether the first load ran.
    pub loaded: bool,
}

/// Adds the DSP graph runtime: loads `config/audio_graph.ron` (missing = a no-op; unreadable or
/// invalid = the graph stays off with one warning) and runs [`dsp_sync`] each frame. Add it after
/// [`crate::AudioPlugin`]; without the [`crate::Audio`] resource it does nothing.
#[derive(Clone, Debug, Default)]
pub struct DspGraphPlugin {
    /// The project root the file is read under; `None` detects it
    /// (`regia_asset::detect_project_root`).
    pub root: Option<PathBuf>,
}

impl Plugin for DspGraphPlugin {
    fn build(&self, app: &mut App) {
        let root = self.root.clone().unwrap_or_else(regia_asset::detect_project_root);
        app.insert_resource(DspGraphSource {
            path: root.join(DSP_GRAPH_PATH),
            loaded: false,
        })
        .add_systems(
            PostUpdate,
            dsp_sync
                .in_set(PostUpdateSet::AudioSync)
                .after(crate::plugin::audio_sync)
                .after(crate::patch_binding::patch_binding_sync),
        );
    }
}

/// `DspSync` (`PostUpdate`/`AudioSync`, after `audio_sync`, ADR-10768): loads the project file on
/// its first run, then advances the modulators by the game-time delta (zero while the game is
/// paused), evaluates and writes. A world without the file pays this one empty system.
pub fn dsp_sync(
    time: Res<regia_app::Time>,
    source: Option<ResMut<DspGraphSource>>,
    audio: Option<ResMut<Audio>>,
) {
    let Some(mut audio) = audio else {
        return;
    };
    if let Some(mut source) = source
        && !source.loaded
    {
        source.loaded = true;
        audio.dsp_set_path(Some(source.path.clone()));
        let _ = audio.dsp_reload();
    }
    audio.dsp_step(f64::from(time.delta_secs()));
}
