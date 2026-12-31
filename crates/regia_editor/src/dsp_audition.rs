// SPDX-License-Identifier: MPL-2.0
//! Offline audition of a DSP graph (spec 130 § 7, ADR-10787): `editor.dsp_audition`.
//!
//! An audition renders a deterministic probe through the graph with the render-out mixer
//! (`Audio::begin_mixdown`, ADR-1520): the edit world's mixer sets its output aside and runs a
//! fresh offline mixer at 48 kHz, so every voice playing in the edit world ends as at a mixdown
//! (ADR-8052) and the play world is not touched. The graph runs on a fresh modulation runtime
//! (`Audio::dsp_set_aside`, game time 0), advanced on fixed game steps of
//! [`AUDITION_STEP_FRAMES`] frames: each step is one `AudioSync` tick, one `DspSync` step and one
//! rendered block, exactly as a game frame of the runtime (spec 130 § 6). The same request
//! therefore renders the same samples, and those are the samples the runtime mixes for the same
//! graph and the same steps. No wall clock, no GPU.
//!
//! The probe is looped on one bus for the whole render: `silence`, `sine_440` (a 440 Hz sine at
//! [`PROBE_SINE_DBFS`]) or `sound:<name>` (a project sound, decoded to memory first). Every
//! requested tap reports the figures the bus meters compute (sample peak and RMS of both
//! channels together, dBFS, floored at `METER_FLOOR_DB`) over the whole render, plus the FNV-1a
//! hash of its samples; the master tap adds the true peak (dBTP, BS.1770-4) of the loudness
//! meter. Taps on other buses are mixdown stems: post-fader, sample-aligned with the mix.
//!
//! The graph comes from the call's `graph` text, else the DSP Graph panel's open document
//! ([`crate::dsp::DspGraphPanel`], work item 8177, with its unsaved edits), else the project's
//! `config/audio_graph.ron`, else none (the probe through the plain mixer). The open document
//! goes through the editor's compile first (`compile_document`, the path of `editor.dsp_compile`
//! and `editor.dsp_save`): any issue, `dsp_graph_cycle` included, refuses the audition with the
//! first issue's code and every issue in `data.errors`. Graph text and the project file answer the
//! error code of the document reader (`AudioGraphDef::from_ron`) or of the runtime
//! (`Audio::dsp_install`), as the runtime would load them.

use std::fmt;
use std::path::Path;

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_audio::bus_meter::METER_FLOOR_DB;
use regia_audio::dsp::compile::compile_document;
use regia_audio::dsp_graph::{
    AudioGraphDef, DSP_GRAPH_PATH, DspGraphError, DspGraphIssue, MAX_DSP_GRAPH_TEXT_BYTES, codes,
};
use regia_audio::{
    Audio, DspLoad, LoopRegion, LoudnessMeter, MAX_MIXDOWN_STEMS, MixdownSettings, PlaybackParams,
    SoundAsset, SoundAssets, SoundClip,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// The sample rate an audition renders at, Hz.
pub const AUDITION_SAMPLE_RATE: u32 = 48_000;

/// The most frames one audition renders (10 s at 48 kHz).
pub const AUDITION_MAX_FRAMES: usize = 480_000;

/// The frames an audition renders when the call names none.
pub const AUDITION_DEFAULT_FRAMES: usize = AUDITION_MAX_FRAMES;

/// Frames per fixed game step: one 60 Hz frame at [`AUDITION_SAMPLE_RATE`]. The last step of a
/// render whose length is not a multiple is shorter, with a game step of the same length.
pub const AUDITION_STEP_FRAMES: usize = 800;

/// The most taps one audition reports: the master and one tap per mixdown stem.
pub const AUDITION_MAX_TAPS: usize = MAX_MIXDOWN_STEMS + 1;

/// The bus the probe plays on and the tap reported when the call names none.
pub const MASTER_BUS: &str = "Master";

/// Frequency of the `sine_440` probe, Hz. A one-second loop holds exactly 440 periods.
pub const PROBE_SINE_HZ: f32 = 440.0;

/// Level of the `sine_440` probe, dBFS (its sample peak with a 0 dB bus chain).
pub const PROBE_SINE_DBFS: f32 = -6.0;

/// FNV-1a 64 offset basis: the hash of an empty render.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64 prime.
const FNV_PRIME: u64 = 0x0100_0000_01b3;

const HINT: &str = "see book/agents/dsp-graph.md (Audition)";

/// The audition error codes this module adds (spec 130 § 8).
pub mod audition_codes {
    /// No edit-world mixer, its output is suspended, or a render-out mixdown is already running.
    pub const MIXER_DOWN: &str = "dsp_audition_mixer_down";
    /// The probe is not `silence`, `sine_440` or `sound:<name>` naming a loadable sound.
    pub const BAD_PROBE: &str = "dsp_bad_probe";
}

/// The probe an audition plays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditionProbe {
    /// Nothing plays: the render holds only what the graph and the mixer add.
    Silence,
    /// A 440 Hz sine at [`PROBE_SINE_DBFS`], looped.
    Sine440,
    /// A project sound by name (`SoundAssets`) or project-relative path, decoded and looped.
    Sound(String),
}

impl AuditionProbe {
    /// Parses `silence`, `sine_440` or `sound:<name>`; `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "silence" => Some(Self::Silence),
            "sine_440" => Some(Self::Sine440),
            _ => text
                .strip_prefix("sound:")
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| Self::Sound(name.to_owned())),
        }
    }

    /// The probe's name as the call writes it.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Silence => "silence".to_owned(),
            Self::Sine440 => "sine_440".to_owned(),
            Self::Sound(name) => format!("sound:{name}"),
        }
    }
}

/// What to render.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditionRequest {
    /// Stereo frames to render, `1..=`[`AUDITION_MAX_FRAMES`].
    pub frames: usize,
    /// The bus the probe plays on.
    pub bus: String,
    /// The buses to report, in order ([`MASTER_BUS`] is the mix after the master limiter).
    pub taps: Vec<String>,
}

impl Default for AuditionRequest {
    fn default() -> Self {
        Self {
            frames: AUDITION_DEFAULT_FRAMES,
            bus: MASTER_BUS.to_owned(),
            taps: vec![MASTER_BUS.to_owned()],
        }
    }
}

/// One tap's figures over the whole render.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditionTap {
    /// The bus.
    pub bus: String,
    /// Sample peak of both channels, dBFS, floored at `METER_FLOOR_DB`.
    pub peak_db: f32,
    /// RMS of both channels together, dBFS, floored at `METER_FLOOR_DB`.
    pub rms_db: f32,
    /// True peak, dBTP (the master only), floored at `METER_FLOOR_DB`.
    pub true_peak_db: Option<f32>,
    /// FNV-1a 64 of the tap's interleaved samples (`f32` bits, little endian).
    pub hash: u64,
    /// NaN or infinite samples (skipped by the figures).
    pub nonfinite_samples: usize,
}

/// A finished audition.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditionReport {
    /// Frames rendered.
    pub frames: usize,
    /// Fixed game steps taken (one `AudioSync` tick, one `DspSync` step, one block each).
    pub steps: usize,
    /// The sample rate, Hz ([`AUDITION_SAMPLE_RATE`]).
    pub sample_rate: u32,
    /// FNV-1a 64 of the master buffer ([`AuditionReport::samples`]).
    pub hash: u64,
    /// One entry per requested tap, in request order.
    pub taps: Vec<AuditionTap>,
    /// The master buffer: interleaved stereo, `frames * 2` samples.
    pub samples: Vec<f32>,
    /// The graph's modulators and modulations, when a graph ran.
    pub graph: Option<(usize, usize)>,
}

/// Why an audition did not render.
#[derive(Clone, Debug, PartialEq)]
pub enum AuditionError {
    /// A request value is out of range or malformed (`dsp_bad_value`).
    BadValue(String),
    /// A tap or the probe bus names no bus of the layout (`dsp_unknown_bus`).
    UnknownBus(String),
    /// The probe is unknown or its sound does not load (`dsp_bad_probe`).
    BadProbe(String),
    /// The mixer cannot render now (`dsp_audition_mixer_down`).
    MixerDown(String),
    /// The graph does not read, compile or install: the reader's, the editor compile's or the
    /// runtime's code, with every finding as `(code, message, modulator, target)`.
    Graph {
        /// The first finding's code.
        code: String,
        /// The whole reason.
        message: String,
        /// Every finding.
        issues: Vec<(String, String, Option<String>, Option<String>)>,
    },
    /// The graph file exists but cannot be read (`dsp_io_failed`).
    Io(String),
}

impl AuditionError {
    /// The stable lowercase code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::BadValue(_) => codes::BAD_VALUE,
            Self::UnknownBus(_) => codes::UNKNOWN_BUS,
            Self::BadProbe(_) => audition_codes::BAD_PROBE,
            Self::MixerDown(_) => audition_codes::MIXER_DOWN,
            Self::Graph { code, .. } => code.as_str(),
            Self::Io(_) => "dsp_io_failed",
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::BadValue(m)
            | Self::UnknownBus(m)
            | Self::BadProbe(m)
            | Self::MixerDown(m)
            | Self::Io(m)
            | Self::Graph { message: m, .. } => m,
        }
    }

    fn issue_rows(issues: &[DspGraphIssue]) -> Vec<(String, String, Option<String>, Option<String>)> {
        issues
            .iter()
            .map(|i| {
                (
                    i.code.to_owned(),
                    i.message.clone(),
                    i.modulator.clone(),
                    i.target.clone(),
                )
            })
            .collect()
    }

    /// The open document's compile issues (`issues` is not empty).
    fn compile(path: &str, issues: &[DspGraphIssue]) -> Self {
        let first = issues.first().map_or(codes::BAD_VALUE, |i| i.code);
        let list = issues
            .iter()
            .map(|i| format!("{}: {}", i.code, i.message))
            .collect::<Vec<_>>()
            .join("; ");
        Self::Graph {
            code: first.to_owned(),
            message: format!(
                "the open DSP graph {path} does not compile ({} issue(s)): {list}",
                issues.len()
            ),
            issues: Self::issue_rows(issues),
        }
    }

    fn graph(error: &DspGraphError) -> Self {
        let issues = Self::issue_rows(error.issues());
        let issues = if issues.is_empty() {
            vec![(error.code().to_owned(), error.to_string(), None, None)]
        } else {
            issues
        };
        Self::Graph {
            code: error.code().to_owned(),
            message: error.to_string(),
            issues,
        }
    }

    /// The protocol error: `data.code` is [`AuditionError::code`]; a graph error lists every
    /// finding in `data.errors`.
    #[must_use]
    pub fn rpc(&self) -> RpcError {
        let mut err = RpcError::new(
            protocol::INVALID_PARAMS,
            self.code(),
            self.message().to_owned(),
            HINT,
        );
        if let Self::Graph { issues, .. } = self
            && let Some(Value::Object(data)) = err.data.as_mut()
        {
            let list = issues
                .iter()
                .map(|(code, message, modulator, target)| {
                    json!({ "code": code, "message": message, "modulator": modulator, "target": target })
                })
                .collect::<Vec<_>>();
            data.insert("errors".into(), Value::Array(list));
        }
        err
    }
}

impl fmt::Display for AuditionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for AuditionError {}

/// The `sine_440` probe: one second at [`AUDITION_SAMPLE_RATE`] (exactly 440 periods, so the
/// loop is seamless) at [`PROBE_SINE_DBFS`].
///
/// # Errors
///
/// Never in practice (the clip is not empty and the rate is not zero); the clip's error otherwise.
pub fn sine_probe() -> Result<SoundAsset, AuditionError> {
    let amplitude = 10f32.powf(PROBE_SINE_DBFS / 20.0);
    let rate = AUDITION_SAMPLE_RATE as usize;
    let samples: Vec<f32> = (0..rate)
        .map(|i| {
            // The phase in whole periods, reduced before the sine so it stays exact over the loop.
            let cycles = (i as u64 * PROBE_SINE_HZ as u64) % rate as u64;
            let phase = cycles as f64 / rate as f64;
            (phase * std::f64::consts::TAU).sin() as f32 * amplitude
        })
        .collect();
    SoundClip::new(samples, AUDITION_SAMPLE_RATE)
        .map(|clip| SoundAsset::from_clip(&clip))
        .map_err(|e| AuditionError::BadProbe(format!("sine_440: {e}")))
}

/// The tap accumulators.
struct TapSum {
    peak: f32,
    sum_sq: f64,
    samples: usize,
    hash: u64,
    nonfinite: usize,
}

impl TapSum {
    fn new() -> Self {
        Self {
            peak: 0.0,
            sum_sq: 0.0,
            samples: 0,
            hash: FNV_OFFSET,
            nonfinite: 0,
        }
    }

    fn push(&mut self, block: &[f32]) {
        self.hash = fnv1a(block, self.hash);
        for &s in block {
            if !s.is_finite() {
                self.nonfinite += 1;
                continue;
            }
            self.peak = self.peak.max(s.abs());
            self.sum_sq += f64::from(s) * f64::from(s);
            self.samples += 1;
        }
    }

    fn finish(&self, bus: &str, true_peak_db: Option<f32>) -> AuditionTap {
        let rms = if self.samples == 0 {
            0.0
        } else {
            (self.sum_sq / self.samples as f64).sqrt() as f32
        };
        AuditionTap {
            bus: bus.to_owned(),
            peak_db: floored_db(self.peak),
            rms_db: floored_db(rms),
            true_peak_db: true_peak_db.map(floor_db),
            hash: self.hash,
            nonfinite_samples: self.nonfinite,
        }
    }
}

/// FNV-1a 64 over the `f32` bits (little endian) of `samples`, continuing from `hash`.
#[must_use]
pub fn fnv1a(samples: &[f32], mut hash: u64) -> u64 {
    for s in samples {
        for b in s.to_bits().to_le_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    hash
}

/// FNV-1a 64 of a whole buffer (from the offset basis).
#[must_use]
pub fn sample_hash(samples: &[f32]) -> u64 {
    fnv1a(samples, FNV_OFFSET)
}

fn floored_db(linear: f32) -> f32 {
    floor_db(20.0 * linear.log10())
}

fn floor_db(db: f32) -> f32 {
    if db.is_nan() {
        METER_FLOOR_DB
    } else {
        db.max(METER_FLOOR_DB)
    }
}

/// Checks `request` against `audio`'s bus layout.
fn check_request(audio: &Audio, request: &AuditionRequest) -> Result<(), AuditionError> {
    if !(1..=AUDITION_MAX_FRAMES).contains(&request.frames) {
        return Err(AuditionError::BadValue(format!(
            "`frames` must be in 1..={AUDITION_MAX_FRAMES} (got {})",
            request.frames
        )));
    }
    if request.taps.is_empty() || request.taps.len() > AUDITION_MAX_TAPS {
        return Err(AuditionError::BadValue(format!(
            "`taps` must name 1..={AUDITION_MAX_TAPS} buses (got {})",
            request.taps.len()
        )));
    }
    let layout = audio.bus_layout();
    let regular = |name: &str| layout.buses.iter().any(|b| b.name == name);
    let send = |name: &str| layout.send_buses.iter().any(|b| b.name == name);
    for (i, tap) in request.taps.iter().enumerate() {
        if request.taps[..i].contains(tap) {
            return Err(AuditionError::BadValue(format!("`taps` lists `{tap}` twice")));
        }
        if !regular(tap) && !send(tap) {
            return Err(AuditionError::UnknownBus(format!(
                "tap `{tap}` names no bus of the layout"
            )));
        }
    }
    if !regular(&request.bus) {
        return Err(AuditionError::UnknownBus(format!(
            "probe bus `{}` names no regular bus of the layout",
            request.bus
        )));
    }
    Ok(())
}

/// Renders `request` on `audio` with `graph` and `probe` (see the module docs). The edit
/// world's voices end (a mixdown), the graph runs on a fresh runtime, and the old runtime and the
/// output are put back afterwards whatever happens.
///
/// # Errors
///
/// [`AuditionError::BadValue`] or [`AuditionError::UnknownBus`] for the request,
/// [`AuditionError::MixerDown`] when the output is suspended, a mixdown runs or a block fails,
/// [`AuditionError::Graph`] with the runtime's code when the graph does not install. Nothing
/// changes on an error raised before the render.
pub fn render_audition(
    audio: &mut Audio,
    graph: Option<&AudioGraphDef>,
    probe: Option<&SoundAsset>,
    request: &AuditionRequest,
) -> Result<AuditionReport, AuditionError> {
    let _span =
        tracing::info_span!(target: "regia_editor", "editor.dsp_audition", frames = request.frames).entered();
    check_request(audio, request)?;
    if audio.output_suspended() {
        return Err(AuditionError::MixerDown(
            "the edit world's audio output is suspended".into(),
        ));
    }
    if audio.mixdown_active() {
        return Err(AuditionError::MixerDown(
            "a render-out mixdown is running on the edit world's mixer".into(),
        ));
    }
    let settings = MixdownSettings {
        sample_rate: AUDITION_SAMPLE_RATE,
        stems: request
            .taps
            .iter()
            .filter(|t| t.as_str() != MASTER_BUS)
            .cloned()
            .collect(),
    };
    audio
        .check_mixdown(&settings)
        .map_err(|e| AuditionError::MixerDown(format!("the mixer refused the take: {e}")))?;
    let previous = audio.dsp_set_aside();
    let sizes = match graph {
        None => None,
        Some(def) => match audio.dsp_install(def) {
            Ok(DspLoad::Loaded {
                modulators,
                modulations,
            }) => Some((modulators, modulations)),
            Ok(_) => None,
            Err(load) => {
                audio.dsp_restore(previous);
                return Err(runtime_refusal(&load));
            }
        },
    };
    if let Err(e) = audio.begin_mixdown(&settings) {
        audio.dsp_restore(previous);
        return Err(AuditionError::MixerDown(format!(
            "the mixer refused the take: {e}"
        )));
    }
    // A mixdown drops its first tick, which would carry a wall-clock delta. The audition has none:
    // a zero tick consumes the drop, so every fixed step below is a whole game tick.
    audio.tick(0.0);
    let rendered = render_steps(audio, probe, request, &settings);
    audio.end_mixdown();
    audio.dsp_restore(previous);
    let (samples, steps, master, stems, true_peak) = rendered?;
    let mut taps = Vec::with_capacity(request.taps.len());
    let mut stem_iter = stems.iter();
    for tap in &request.taps {
        if tap == MASTER_BUS {
            taps.push(master.finish(tap, Some(true_peak)));
        } else if let Some(sum) = stem_iter.next() {
            taps.push(sum.finish(tap, None));
        }
    }
    Ok(AuditionReport {
        frames: request.frames,
        steps,
        sample_rate: AUDITION_SAMPLE_RATE,
        hash: master.hash,
        taps,
        samples,
        graph: sizes,
    })
}

type Rendered = (Vec<f32>, usize, TapSum, Vec<TapSum>, f32);

/// The fixed-step loop inside a running mixdown.
fn render_steps(
    audio: &mut Audio,
    probe: Option<&SoundAsset>,
    request: &AuditionRequest,
    settings: &MixdownSettings,
) -> Result<Rendered, AuditionError> {
    if let Some(asset) = probe {
        let params = PlaybackParams {
            bus: Some(request.bus.clone()),
            loop_region: Some(LoopRegion {
                start_secs: 0.0,
                end_secs: None,
            }),
            ..PlaybackParams::default()
        };
        audio
            .start_asset(asset, params)
            .map_err(|e| AuditionError::BadProbe(format!("the probe did not start: {e}")))?;
    }
    let mut loudness = LoudnessMeter::new(2, AUDITION_SAMPLE_RATE)
        .map_err(|e| AuditionError::MixerDown(format!("loudness meter: {e}")))?;
    let mut samples = Vec::with_capacity(request.frames * 2);
    let mut master = TapSum::new();
    let mut stems: Vec<TapSum> = settings.stems.iter().map(|_| TapSum::new()).collect();
    let mut remaining = request.frames;
    let mut steps = 0;
    while remaining > 0 {
        let frames = remaining.min(AUDITION_STEP_FRAMES);
        let dt = frames as f64 / f64::from(AUDITION_SAMPLE_RATE);
        audio.tick(dt);
        audio.dsp_step(dt);
        let block = audio
            .render_mixdown(frames)
            .map_err(|e| AuditionError::MixerDown(format!("block {steps} did not render: {e}")))?;
        master.push(&block.mix);
        loudness.push(&block.mix);
        samples.extend_from_slice(&block.mix);
        for (sum, stem) in stems.iter_mut().zip(&block.stems) {
            sum.push(stem);
        }
        remaining -= frames;
        steps += 1;
    }
    Ok((samples, steps, master, stems, loudness.true_peak_db()))
}

fn runtime_refusal(load: &DspLoad) -> AuditionError {
    match load {
        DspLoad::Off { code, message } => AuditionError::Graph {
            code: code.clone(),
            message: message.clone(),
            issues: message
                .split("; ")
                .map(|part| {
                    let code = part.split(": ").next().unwrap_or(code).to_owned();
                    (code, part.to_owned(), None, None)
                })
                .collect(),
        },
        other => AuditionError::Graph {
            code: codes::PARSE_FAILED.to_owned(),
            message: format!("the runtime did not install the graph: {other:?}"),
            issues: Vec::new(),
        },
    }
}

// ------------------------------------------------------------------------ agent method

/// Where the rendered graph came from.
fn graph_source(
    world: &World,
    params: &Value,
) -> Result<(Option<AudioGraphDef>, &'static str), AuditionError> {
    match params.get("graph") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if text.len() > MAX_DSP_GRAPH_TEXT_BYTES {
                return Err(AuditionError::BadValue(format!(
                    "`graph` is {} bytes; at most {MAX_DSP_GRAPH_TEXT_BYTES}",
                    text.len()
                )));
            }
            let def = AudioGraphDef::from_ron(text).map_err(|e| AuditionError::graph(&e))?;
            return Ok((Some(def), "param"));
        }
        Some(_) => {
            return Err(AuditionError::BadValue(
                "`graph` must be dsp-graph RON text".into(),
            ));
        }
    }
    if let Some(def) = open_document(world)? {
        return Ok((Some(def), "document"));
    }
    let Some(root) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
    else {
        return Ok((None, "none"));
    };
    read_project_graph(&root)
}

/// The DSP Graph panel's open document as edited (saved or not), after the editor's compile
/// (work item 8177: validation in one pass against the project names read at open, and the
/// modulation-loop check). `None` when no document is open.
fn open_document(world: &World) -> Result<Option<AudioGraphDef>, AuditionError> {
    let Some(panel) = world.get_resource::<crate::dsp::DspGraphPanel>() else {
        return Ok(None);
    };
    let Some(doc) = panel.doc() else {
        return Ok(None);
    };
    let report = compile_document(&doc.def, &panel.targets);
    if !report.ok() {
        return Err(AuditionError::compile(&doc.path, &report.issues));
    }
    Ok(Some(doc.def.clone()))
}

fn read_project_graph(root: &Path) -> Result<(Option<AudioGraphDef>, &'static str), AuditionError> {
    let path = root.join(DSP_GRAPH_PATH);
    let text = match regia_agent::confined_fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, "none")),
        Err(e) => return Err(AuditionError::Io(format!("{DSP_GRAPH_PATH}: {e}"))),
    };
    let def = AudioGraphDef::from_ron(&text).map_err(|e| AuditionError::graph(&e))?;
    Ok((Some(def), "file"))
}

/// The probe's sound (`None` for silence).
fn probe_asset(world: &World, probe: &AuditionProbe) -> Result<Option<SoundAsset>, AuditionError> {
    let asset = match probe {
        AuditionProbe::Silence => return Ok(None),
        AuditionProbe::Sine440 => return sine_probe().map(Some),
        AuditionProbe::Sound(name) => {
            if let Some(asset) = world.get_resource::<SoundAssets>().and_then(|s| s.by_name(name)) {
                asset.clone()
            } else {
                let root = world
                    .get_resource::<crate::agent_ext::EditorProject>()
                    .and_then(|p| p.root.clone())
                    .ok_or_else(|| {
                        AuditionError::BadProbe(format!("no sound `{name}` and no project to read it from"))
                    })?;
                let path = regia_core::project_path::resolve_read(&root, name)
                    .map_err(|e| AuditionError::BadProbe(format!("sound `{name}`: {e}")))?;
                SoundAsset::from_file_static(&path)
                    .map_err(|e| AuditionError::BadProbe(format!("sound `{name}`: {e}")))?
            }
        }
    };
    // A streaming sound decodes on its own thread; the audition plays fully decoded samples.
    if asset.is_streaming() {
        return asset
            .decode_to_memory()
            .map(Some)
            .map_err(|e| AuditionError::BadProbe(format!("{}: {e}", probe.name())));
    }
    Ok(Some(asset))
}

fn read_request(params: &Value) -> Result<(AuditionRequest, AuditionProbe), AuditionError> {
    let mut request = AuditionRequest::default();
    match params.get("frames") {
        None | Some(Value::Null) => {}
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|n| (1..=AUDITION_MAX_FRAMES as u64).contains(n));
            match n {
                Some(n) => request.frames = n as usize,
                None => {
                    return Err(AuditionError::BadValue(format!(
                        "`frames` must be an integer in 1..={AUDITION_MAX_FRAMES} (got {v})"
                    )));
                }
            }
        }
    }
    let probe = match params.get("probe") {
        None | Some(Value::Null) => AuditionProbe::Sine440,
        Some(Value::String(text)) => AuditionProbe::parse(text).ok_or_else(|| {
            AuditionError::BadProbe(format!(
                "unknown probe `{text}`: use silence, sine_440 or sound:<name>"
            ))
        })?,
        Some(other) => {
            return Err(AuditionError::BadProbe(format!(
                "`probe` must be a string (got {other})"
            )));
        }
    };
    match params.get("bus") {
        None | Some(Value::Null) => {}
        Some(Value::String(bus)) => request.bus = bus.clone(),
        Some(other) => {
            return Err(AuditionError::BadValue(format!(
                "`bus` must be a bus name (got {other})"
            )));
        }
    }
    match params.get("taps") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) => {
            request.taps = list
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| AuditionError::BadValue("`taps` must be a list of bus names".into()))?;
        }
        Some(other) => {
            return Err(AuditionError::BadValue(format!(
                "`taps` must be a list of bus names (got {other})"
            )));
        }
    }
    Ok((request, probe))
}

fn report_json(
    report: &AuditionReport,
    probe: &AuditionProbe,
    request: &AuditionRequest,
    source: &str,
) -> Value {
    let taps = report
        .taps
        .iter()
        .map(|t| {
            let mut tap = json!({
                "bus": t.bus,
                "peak_db": t.peak_db,
                "rms_db": t.rms_db,
                "hash": format!("{:016x}", t.hash),
                "nonfinite_samples": t.nonfinite_samples,
            });
            if let Some(tp) = t.true_peak_db {
                tap["true_peak_db"] = json!(tp);
            }
            tap
        })
        .collect::<Vec<_>>();
    json!({
        "frames": report.frames,
        "steps": report.steps,
        "step_frames": AUDITION_STEP_FRAMES,
        "sample_rate": report.sample_rate,
        "probe": probe.name(),
        "bus": request.bus,
        "graph": {
            "source": source,
            "modulators": report.graph.map(|g| g.0),
            "modulations": report.graph.map(|g| g.1),
        },
        "hash": format!("{:016x}", report.hash),
        "taps": taps,
    })
}

fn audition(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (request, probe) = read_request(params).map_err(|e| e.rpc())?;
    let (graph, source) = graph_source(world, params).map_err(|e| e.rpc())?;
    if world.get_resource::<Audio>().is_none() {
        return Err(AuditionError::MixerDown("the edit world has no audio mixer".into()).rpc());
    }
    let asset = probe_asset(world, &probe).map_err(|e| e.rpc())?;
    let Some(mut audio) = world.get_resource_mut::<Audio>() else {
        return Err(AuditionError::MixerDown("the edit world has no audio mixer".into()).rpc());
    };
    let report =
        render_audition(&mut audio, graph.as_ref(), asset.as_ref(), &request).map_err(|e| e.rpc())?;
    Ok(report_json(&report, &probe, &request, source))
}

const PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "frames",
        kind: "integer",
        required: false,
        description: "Stereo frames to render at 48 kHz, 1..=480000 (default 480000, 10 s).",
    },
    ParamSchema {
        name: "probe",
        kind: "string",
        required: false,
        description: "silence, sine_440 (440 Hz at -6 dBFS; the default) or sound:<name> (a project sound), looped.",
    },
    ParamSchema {
        name: "bus",
        kind: "string",
        required: false,
        description: "The bus the probe plays on (default Master).",
    },
    ParamSchema {
        name: "taps",
        kind: "array",
        required: false,
        description: "Buses to report, Master or any bus or send bus, at most 33 (default [\"Master\"]).",
    },
    ParamSchema {
        name: "graph",
        kind: "string",
        required: false,
        description: "dsp-graph RON text to render; default the DSP Graph panel's open document (compiled first), else config/audio_graph.ron.",
    },
];

const RESULT: &str = "{ frames, steps, step_frames, sample_rate, probe, bus, graph: { source: param|document|file|none, \
    modulators, modulations }, hash, taps: [{ bus, peak_db, rms_db, true_peak_db (Master), hash, nonfinite_samples }] }";

/// `editor.dsp_audition`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.dsp_audition",
            tool: "dsp_audition",
            description: "Render a probe (silence, a -6 dBFS 440 Hz sine or a project sound) through the DSP graph \
                with the offline render-out mixer on fixed 60 Hz game steps, and return per tap the peak and RMS \
                (dBFS), the master's true peak and the sample hash. Deterministic; ends the edit world's playing \
                voices like a mixdown; does not touch the play world.",
            params: PARAMS,
            result: RESULT,
            mutating: false,
            permission: Permission::Read,
        },
        audition as Handler,
    )]
}
