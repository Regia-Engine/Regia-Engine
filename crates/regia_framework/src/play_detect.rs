// SPDX-License-Identifier: MPL-2.0
//! Playtest detectors and the key-track v1 writer (spec 41 §§ 14.1 and 14.3, ADR-16403).
//!
//! Detectors step on fixed frames. The same observations produce the same findings, so a replay
//! matches a live run. A finding is a lead: the watched set is the player transform, linear
//! velocity, animation state and UI focus, plus anything the caller names or reports with
//! [`PlayDetect::note_effect`].
//!
//! [`KeyTrackWriter`] emits key track v1 (`Section`, `Wait`, `Press`, `Release`, target
//! `input.<action>`). v1 has no analog step, so a recording stores digital edges only.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use regia_app::prelude::*;

/// How many findings the ring keeps. Older rows drop; sequence numbers keep increasing.
const FINDING_CAP: usize = 1024;
/// Script-fault keys remembered so a repeated line is one finding. Past this, the oldest key
/// can be reported again.
const FAULT_MEMORY: usize = 4096;
/// Silent-emitter watches kept. Past it, the oldest watch of an emitter no longer observed goes.
const AUDIO_MEMORY: usize = 4096;
/// Effects and pending faults kept for the next step.
const NOTE_CAP: usize = 256;
/// One screenshot request per kind is at least this many frames after the previous one.
const CAPTURE_GAP_FRAMES: u64 = 600;

/// `dead_control`: a bound action fired and the watched state did not change.
pub const KIND_DEAD_CONTROL: &str = "dead_control";
/// `soft_lock`: input is live and the progress metric is unchanged.
pub const KIND_SOFT_LOCK: &str = "soft_lock";
/// `script_error`: a new log or script fault.
pub const KIND_SCRIPT_ERROR: &str = "script_error";
/// `silent_audio`: a requested or expected emitter stayed silent.
pub const KIND_SILENT_AUDIO: &str = "silent_audio";

/// Frames a dead-control or silent-audio watch stays open when the caller omits the param.
pub const DEFAULT_WINDOW_FRAMES: u32 = 30;
/// Frames since an action trigger that still count as live input.
pub const DEFAULT_INPUT_FRAMES: u32 = 120;
/// Frames the progress metric must stay unchanged.
pub const DEFAULT_STALL_FRAMES: u32 = 1200;
/// Loudness below this, in dB, counts as silence.
pub const DEFAULT_MIN_DB: f32 = -60.0;

/// A detector kind the arming call can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DetectKind {
    /// Bound action with no watched change.
    DeadControl,
    /// Live input and a stalled progress metric.
    SoftLock,
    /// New script or log fault.
    ScriptError,
    /// Silent emitter after a play request, or an expected emitter.
    SilentAudio,
}

impl DetectKind {
    /// The protocol string (`dead_control`, `soft_lock`, `script_error`, `silent_audio`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeadControl => KIND_DEAD_CONTROL,
            Self::SoftLock => KIND_SOFT_LOCK,
            Self::ScriptError => KIND_SCRIPT_ERROR,
            Self::SilentAudio => KIND_SILENT_AUDIO,
        }
    }

    /// Parses a protocol kind. Anything else is [`None`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            KIND_DEAD_CONTROL => Some(Self::DeadControl),
            KIND_SOFT_LOCK => Some(Self::SoftLock),
            KIND_SCRIPT_ERROR => Some(Self::ScriptError),
            KIND_SILENT_AUDIO => Some(Self::SilentAudio),
            _ => None,
        }
    }
}

/// Why `playtest.detect` was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectError {
    /// `enable` named a kind this build does not run.
    UnknownKind(String),
}

impl DetectError {
    /// Stable protocol code: `detect_unknown_kind`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownKind(_) => "detect_unknown_kind",
        }
    }
}

impl std::fmt::Display for DetectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKind(name) => write!(f, "unknown detector kind `{name}`"),
        }
    }
}

/// Knobs for an armed set. Omitted protocol fields use the defaults on [`DetectParams::default`].
#[derive(Debug, Clone, PartialEq)]
pub struct DetectParams {
    /// Dead-control and silent-audio window, in fixed steps.
    pub window_frames: u32,
    /// How recently an action must have fired for input to count as live.
    pub input_frames: u32,
    /// How long the progress metric must stay unchanged.
    pub stall_frames: u32,
    /// Silence threshold in dB. A voice quieter than this is silent.
    pub min_db: f32,
    /// Bound actions that do not open a dead-control watch.
    pub ignore_actions: Vec<String>,
    /// Extra watch tokens. The sampler folds them into [`Observation::watch_digest`].
    pub watch: Vec<String>,
    /// When set, the soft-lock metric is [`Observation::custom_metric`] instead of position,
    /// open screens and the level id.
    pub metric: Option<String>,
    /// Emitter ids (entity bits, name or tag) that are watched even without a play request.
    pub expect_audio: Vec<String>,
    /// When true, a finding may ask for one screenshot, at most one per kind per
    /// `CAPTURE_GAP_FRAMES` (600) frames.
    pub capture: bool,
}

impl Default for DetectParams {
    fn default() -> Self {
        Self {
            window_frames: DEFAULT_WINDOW_FRAMES,
            input_frames: DEFAULT_INPUT_FRAMES,
            stall_frames: DEFAULT_STALL_FRAMES,
            min_db: DEFAULT_MIN_DB,
            ignore_actions: Vec::new(),
            watch: Vec::new(),
            metric: None,
            expect_audio: Vec::new(),
            capture: false,
        }
    }
}

/// One script or log fault the sampler observed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScriptFault {
    /// Where it came from (`log`, a mod id, or another host label).
    pub source: String,
    /// The fault text. Identity is `(source, text)`, not a fuzzy match.
    pub text: String,
}

/// One emitter the sampler measured this step.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioObs {
    /// Entity bits, name or tag, matching [`DetectParams::expect_audio`] when that list names it.
    pub id: String,
    /// Live voices on that emitter. Zero is silent.
    pub voices: u32,
    /// Loudest live voice in dB. `None` when there is no voice.
    pub peak_db: Option<f32>,
    /// A play was requested this step, including a request that started no voice.
    pub play_requested: bool,
}

/// What the world looked like on one fixed step. The engine does not read the ECS itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    /// Render or game frame counter.
    pub frame: u64,
    /// Fixed-step counter. Findings store this beside `frame`.
    pub tick: u64,
    /// Bound actions that fired this step. Order does not matter; the engine sorts them.
    pub triggered_actions: Vec<String>,
    /// Player translation (xyz), rotation (xyzw) and scale (xyz), metres and a unit quaternion.
    pub transform: [f32; 10],
    /// Player linear velocity, metres per second.
    pub velocity: [f32; 3],
    /// Animation state name. Empty when the player has no animator.
    pub anim_state: String,
    /// UI focus identity. Empty when nothing is focused.
    pub ui_focus: String,
    /// Open screen ids. The engine sorts them into the soft-lock metric.
    pub open_screens: Vec<String>,
    /// Current level id, display text.
    pub level_name: String,
    /// Snapshot for [`DetectParams::metric`]. `None` is an empty metric.
    pub custom_metric: Option<String>,
    /// Extra watched state. Included in the dead-control digest as exact text.
    pub watch_digest: String,
    /// Actions whose readers wrote something this step. A listed action does not go dead.
    pub effects: Vec<String>,
    /// New log lines already classified as faults.
    pub script_faults: Vec<ScriptFault>,
    /// Emitters measured this step.
    pub audio: Vec<AudioObs>,
    /// Recording clock in virtual milliseconds. `None` uses [`PlayDetect::set_recording`].
    pub track_offset_ms: Option<u64>,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            frame: 0,
            tick: 0,
            triggered_actions: Vec::new(),
            transform: [0.0; 10],
            velocity: [0.0; 3],
            anim_state: String::new(),
            ui_focus: String::new(),
            open_screens: Vec::new(),
            level_name: String::new(),
            custom_metric: None,
            watch_digest: String::new(),
            effects: Vec::new(),
            script_faults: Vec::new(),
            audio: Vec::new(),
            track_offset_ms: None,
        }
    }
}

/// Who a finding is about. Exactly one of the three is set on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindingSubject {
    /// An input action name.
    Action(String),
    /// An entity identity (bits or name).
    Entity(String),
    /// An emitter identity.
    Emitter(String),
}

/// One detector lead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Monotonic id, starting at 1. Survives disarm.
    pub seq: u64,
    /// [`DetectKind::as_str`].
    pub kind: String,
    /// Frame of the step that emitted the finding.
    pub frame: u64,
    /// Tick of that step.
    pub tick: u64,
    /// Action, entity or emitter.
    pub subject: FindingSubject,
    /// Human text. A lead, not a verdict.
    pub text: String,
    /// Virtual milliseconds on the key-track clock, when a recording is open.
    pub track_offset_ms: Option<u64>,
    /// `true` when this finding should receive one screenshot.
    pub wants_capture: bool,
    /// Path filled by [`PlayDetect::attach_screenshot`].
    pub screenshot: Option<String>,
}

#[derive(Debug, Clone)]
struct DeadWatch {
    start_frame: u64,
    baseline: String,
    start_offset_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct AudioWatch {
    start_frame: u64,
    emitted: bool,
}

/// Detector state for one play session. Idle while nothing is armed: [`PlayDetect::step`]
/// returns no findings and does not advance episode counters.
#[derive(Resource, Debug, Clone)]
pub struct PlayDetect {
    kinds: BTreeSet<DetectKind>,
    params: DetectParams,
    findings: VecDeque<Finding>,
    next_seq: u64,
    tick: u64,
    last_digest: Option<String>,
    dead: BTreeMap<String, DeadWatch>,
    metric: String,
    stall: u32,
    /// `u32::MAX` until an action fires, then frames since that fire.
    input_age: u32,
    stall_emitted: bool,
    seen_faults: BTreeSet<String>,
    fault_order: VecDeque<String>,
    pending_faults: VecDeque<ScriptFault>,
    pending_effects: VecDeque<String>,
    metric_note: Option<String>,
    audio: BTreeMap<String, AudioWatch>,
    last_capture: BTreeMap<String, u64>,
    recording_ms: Option<u64>,
    log_cursor: u64,
}

impl Default for PlayDetect {
    fn default() -> Self {
        Self {
            kinds: BTreeSet::new(),
            params: DetectParams::default(),
            findings: VecDeque::new(),
            next_seq: 1,
            tick: 0,
            last_digest: None,
            dead: BTreeMap::new(),
            metric: String::new(),
            stall: 0,
            input_age: u32::MAX,
            stall_emitted: false,
            seen_faults: BTreeSet::new(),
            fault_order: VecDeque::new(),
            pending_faults: VecDeque::new(),
            pending_effects: VecDeque::new(),
            metric_note: None,
            audio: BTreeMap::new(),
            last_capture: BTreeMap::new(),
            recording_ms: None,
            log_cursor: 0,
        }
    }
}

impl PlayDetect {
    /// Whether any detector is armed.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        !self.kinds.is_empty()
    }

    /// Whether `script_error` is armed. The Lua host uses this to skip a copy when idle.
    #[must_use]
    pub fn watches_script(&self) -> bool {
        self.kinds.contains(&DetectKind::ScriptError)
    }

    /// Armed kinds, in protocol order.
    #[must_use]
    pub fn kinds(&self) -> Vec<DetectKind> {
        self.kinds.iter().copied().collect()
    }

    /// The params from the last successful arm.
    #[must_use]
    pub fn params(&self) -> &DetectParams {
        &self.params
    }

    /// Log-ring cursor (`seq` of the next record to read).
    #[must_use]
    pub fn log_cursor(&self) -> u64 {
        self.log_cursor
    }

    /// Advances the log-ring cursor after the sampler has classified a page.
    pub fn set_log_cursor(&mut self, seq: u64) {
        self.log_cursor = seq;
    }

    /// The next fixed-step tick, then advances it. The sampler puts this on the observation.
    pub fn next_tick(&mut self) -> u64 {
        let tick = self.tick;
        self.tick = self.tick.saturating_add(1);
        tick
    }

    /// Arms `names`. An empty list disarms and keeps findings. An unknown name arms nothing.
    ///
    /// # Errors
    ///
    /// [`DetectError::UnknownKind`] when a name is not one of the four kinds.
    pub fn set_enabled(&mut self, names: &[&str], params: DetectParams) -> Result<(), DetectError> {
        if names.is_empty() {
            self.disarm();
            return Ok(());
        }
        let mut kinds = BTreeSet::new();
        for name in names {
            let kind = DetectKind::parse(name).ok_or_else(|| DetectError::UnknownKind(name.to_string()))?;
            kinds.insert(kind);
        }
        self.kinds = kinds;
        self.params = params;
        self.reset_episodes();
        Ok(())
    }

    /// Clears the armed set. Findings, sequence numbers and remembered script faults stay.
    pub fn disarm(&mut self) {
        self.kinds.clear();
        self.reset_episodes();
    }

    /// Virtual milliseconds of an open key-track recording. `None` clears it, and findings then
    /// carry a null offset unless the observation sets one.
    pub fn set_recording(&mut self, offset_ms: Option<u64>) {
        self.recording_ms = offset_ms;
    }

    /// The recording clock, if [`PlayDetect::set_recording`] was given one.
    #[must_use]
    pub fn recording_ms(&self) -> Option<u64> {
        self.recording_ms
    }

    /// Reports that a system which reads `action` wrote state this step. A dead-control watch
    /// for that action closes without a finding.
    pub fn note_effect(&mut self, action: &str) {
        if !self.kinds.contains(&DetectKind::DeadControl) {
            return;
        }
        push_capped(&mut self.pending_effects, action.to_string(), NOTE_CAP);
    }

    /// Queues a script fault. Ignored unless `script_error` is armed. Repeated `(source, text)`
    /// pairs produce one finding.
    pub fn note_script_error(&mut self, source: &str, text: &str) {
        if !self.watches_script() {
            return;
        }
        push_capped(
            &mut self.pending_faults,
            ScriptFault {
                source: source.to_string(),
                text: text.to_string(),
            },
            NOTE_CAP,
        );
    }

    /// The soft-lock snapshot used when [`DetectParams::metric`] is set. The sampler copies it
    /// onto the observation; callers that own the field write it here each step.
    pub fn note_metric(&mut self, value: &str) {
        self.metric_note = Some(value.to_string());
    }

    /// The last [`PlayDetect::note_metric`] value.
    #[must_use]
    pub fn metric_note(&self) -> Option<&str> {
        self.metric_note.as_deref()
    }

    /// Drains effects noted since the previous step. The sampler puts them on the observation.
    pub fn take_effects(&mut self) -> Vec<String> {
        self.pending_effects.drain(..).collect()
    }

    /// Runs one fixed step. Returns the findings emitted on this step, oldest first.
    #[must_use]
    pub fn step(&mut self, obs: &Observation) -> Vec<Finding> {
        if self.kinds.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let offset = obs.track_offset_ms.or(self.recording_ms);
        if self.kinds.contains(&DetectKind::DeadControl) {
            self.step_dead(obs, offset, &mut out);
        }
        if self.kinds.contains(&DetectKind::SoftLock) {
            self.step_soft(obs, offset, &mut out);
        }
        if self.kinds.contains(&DetectKind::ScriptError) {
            self.step_script(obs, offset, &mut out);
        }
        if self.kinds.contains(&DetectKind::SilentAudio) {
            self.step_audio(obs, offset, &mut out);
        }
        out
    }

    /// Findings with `seq > since`, oldest first.
    #[must_use]
    pub fn findings_since(&self, since: u64) -> Vec<Finding> {
        self.findings.iter().filter(|f| f.seq > since).cloned().collect()
    }

    /// The next sequence number that will be assigned.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Stores `path` on finding `seq` when that finding asked for a capture.
    pub fn attach_screenshot(&mut self, seq: u64, path: impl Into<String>) -> bool {
        let Some(found) = self.findings.iter_mut().find(|f| f.seq == seq) else {
            return false;
        };
        if !found.wants_capture {
            return false;
        }
        found.screenshot = Some(path.into());
        found.wants_capture = false;
        true
    }

    /// Records a `soft_lock` finding emitted by the player driver (ADR-16452) when detectors are
    /// armed. Returns `None` while disarmed.
    pub fn record_soft_lock(
        &mut self,
        frame: u64,
        subject: FindingSubject,
        text: impl Into<String>,
    ) -> Option<Finding> {
        if self.kinds.is_empty() {
            return None;
        }
        let obs = Observation {
            frame,
            tick: self.tick,
            ..Observation::default()
        };
        let mut out = Vec::with_capacity(1);
        self.emit(
            DetectKind::SoftLock,
            &obs,
            self.recording_ms,
            subject,
            text.into(),
            &mut out,
        );
        out.pop()
    }

    fn reset_episodes(&mut self) {
        self.last_digest = None;
        self.dead.clear();
        self.metric.clear();
        self.stall = 0;
        self.input_age = u32::MAX;
        self.stall_emitted = false;
        self.audio.clear();
        self.last_capture.clear();
        self.pending_effects.clear();
    }

    fn step_dead(&mut self, obs: &Observation, offset: Option<u64>, out: &mut Vec<Finding>) {
        let digest = dead_digest(obs);
        let mut effects: BTreeSet<String> = obs.effects.iter().cloned().collect();
        effects.extend(self.pending_effects.drain(..));
        let ignored: BTreeSet<&str> = self.params.ignore_actions.iter().map(String::as_str).collect();
        let window = u64::from(self.params.window_frames);
        let mut triggered: Vec<&str> = obs
            .triggered_actions
            .iter()
            .map(String::as_str)
            .filter(|name| !ignored.contains(name))
            .collect();
        triggered.sort_unstable();
        triggered.dedup();

        let open: Vec<String> = self.dead.keys().cloned().collect();
        for action in open {
            let changed =
                effects.contains(&action) || self.dead.get(&action).is_some_and(|w| w.baseline != digest);
            if changed {
                self.dead.remove(&action);
                continue;
            }
            let (start, start_offset) = self
                .dead
                .get(&action)
                .map(|w| (w.start_frame, w.start_offset_ms))
                .unwrap_or((obs.frame, None));
            if obs.frame.saturating_sub(start) >= window {
                let text = format!(
                    "action {action} triggered at frame {start}; no watched state changed in {window} frames"
                );
                self.emit(
                    DetectKind::DeadControl,
                    obs,
                    offset.or(start_offset),
                    FindingSubject::Action(action.clone()),
                    text,
                    out,
                );
                self.dead.remove(&action);
            }
        }

        let changed_this_step = self.last_digest.as_ref().is_some_and(|prev| prev != &digest);
        for action in triggered {
            if self.dead.contains_key(action) || effects.contains(action) || changed_this_step {
                continue;
            }
            self.dead.insert(
                action.to_string(),
                DeadWatch {
                    start_frame: obs.frame,
                    baseline: digest.clone(),
                    start_offset_ms: offset,
                },
            );
            if window == 0 {
                let text = format!(
                    "action {action} triggered at frame {frame}; no watched state changed in 0 frames",
                    frame = obs.frame
                );
                self.emit(
                    DetectKind::DeadControl,
                    obs,
                    offset,
                    FindingSubject::Action(action.to_string()),
                    text,
                    out,
                );
                self.dead.remove(action);
            }
        }
        self.last_digest = Some(digest);
    }

    fn step_soft(&mut self, obs: &Observation, offset: Option<u64>, out: &mut Vec<Finding>) {
        let metric = if self.params.metric.is_some() {
            obs.custom_metric
                .clone()
                .unwrap_or_else(|| self.metric_note.clone().unwrap_or_default())
        } else {
            progress_metric(obs)
        };
        if metric != self.metric {
            self.metric = metric;
            self.stall = 1;
            self.stall_emitted = false;
        } else {
            self.stall = self.stall.saturating_add(1);
        }
        if obs.triggered_actions.is_empty() {
            if self.input_age < u32::MAX {
                self.input_age = self.input_age.saturating_add(1);
            }
        } else {
            self.input_age = 0;
        }
        let live = self.input_age < self.params.input_frames;
        if live && self.stall >= self.params.stall_frames && !self.stall_emitted {
            let text = format!(
                "progress unchanged for {} frames while input was live",
                self.stall
            );
            self.emit(
                DetectKind::SoftLock,
                obs,
                offset,
                FindingSubject::Entity(obs.level_name.clone()),
                text,
                out,
            );
            self.stall_emitted = true;
        }
    }

    fn step_script(&mut self, obs: &Observation, offset: Option<u64>, out: &mut Vec<Finding>) {
        let mut faults = obs.script_faults.clone();
        faults.extend(self.pending_faults.drain(..));
        faults.sort();
        faults.dedup();
        for fault in faults {
            let key = format!("{}\0{}", fault.source, fault.text);
            if !self.remember_fault(key) {
                continue;
            }
            let text = format!("{}: {}", fault.source, fault.text);
            self.emit(
                DetectKind::ScriptError,
                obs,
                offset,
                FindingSubject::Entity(fault.source),
                text,
                out,
            );
        }
    }

    fn step_audio(&mut self, obs: &Observation, offset: Option<u64>, out: &mut Vec<Finding>) {
        let mut rows: BTreeMap<String, AudioObs> = BTreeMap::new();
        for row in &obs.audio {
            rows.insert(row.id.clone(), row.clone());
        }
        for id in &self.params.expect_audio {
            rows.entry(id.clone()).or_insert_with(|| AudioObs {
                id: id.clone(),
                voices: 0,
                peak_db: None,
                play_requested: false,
            });
        }
        let window = u64::from(self.params.window_frames);
        let min_db = self.params.min_db;
        let ids: Vec<String> = rows.keys().cloned().collect();
        for id in ids {
            let Some(row) = rows.get(&id).cloned() else {
                continue;
            };
            let silent = row.voices == 0 || row.peak_db.is_none_or(|db| db < min_db);
            let watched = row.play_requested || self.params.expect_audio.iter().any(|e| e == &id);
            if !silent {
                self.audio.remove(&id);
                continue;
            }
            if !watched && !self.audio.contains_key(&id) {
                continue;
            }
            let (start_frame, emitted) = {
                let entry = self.audio.entry(id.clone()).or_insert(AudioWatch {
                    start_frame: obs.frame,
                    emitted: false,
                });
                (entry.start_frame, entry.emitted)
            };
            if obs.frame.saturating_sub(start_frame) >= window && !emitted {
                if let Some(entry) = self.audio.get_mut(&id) {
                    entry.emitted = true;
                }
                let text = format!("emitter {id} silent for {window} frames (below {min_db} dB or no voice)");
                self.emit(
                    DetectKind::SilentAudio,
                    obs,
                    offset,
                    FindingSubject::Emitter(id),
                    text,
                    out,
                );
            }
        }
        self.trim_audio(&rows);
    }

    /// Keeps [`AUDIO_MEMORY`] watches: an emitter that despawned while silent is never observed as
    /// audible, which is what ends a watch.
    fn trim_audio(&mut self, rows: &BTreeMap<String, AudioObs>) {
        let extra = self.audio.len().saturating_sub(AUDIO_MEMORY);
        if extra == 0 {
            return;
        }
        let mut absent: Vec<(u64, String)> = self
            .audio
            .iter()
            .filter(|(id, _)| !rows.contains_key(*id))
            .map(|(id, watch)| (watch.start_frame, id.clone()))
            .collect();
        absent.sort_unstable();
        for (_, id) in absent.into_iter().take(extra) {
            self.audio.remove(&id);
        }
    }

    fn remember_fault(&mut self, key: String) -> bool {
        if !self.seen_faults.insert(key.clone()) {
            return false;
        }
        self.fault_order.push_back(key);
        while self.fault_order.len() > FAULT_MEMORY {
            if let Some(old) = self.fault_order.pop_front() {
                self.seen_faults.remove(&old);
            }
        }
        true
    }

    fn emit(
        &mut self,
        kind: DetectKind,
        obs: &Observation,
        offset: Option<u64>,
        subject: FindingSubject,
        text: String,
        out: &mut Vec<Finding>,
    ) {
        let kind_name = kind.as_str();
        let wants_capture = self.params.capture && self.capture_due(kind_name, obs.frame);
        if wants_capture {
            self.last_capture.insert(kind_name.to_string(), obs.frame);
        }
        let finding = Finding {
            seq: self.next_seq,
            kind: kind_name.to_string(),
            frame: obs.frame,
            tick: obs.tick,
            subject,
            text,
            track_offset_ms: offset,
            wants_capture,
            screenshot: None,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        if self.findings.len() == FINDING_CAP {
            self.findings.pop_front();
        }
        out.push(finding.clone());
        self.findings.push_back(finding);
    }

    fn capture_due(&self, kind: &str, frame: u64) -> bool {
        match self.last_capture.get(kind) {
            None => true,
            Some(prev) => frame.saturating_sub(*prev) >= CAPTURE_GAP_FRAMES,
        }
    }
}

fn push_capped<T>(queue: &mut VecDeque<T>, item: T, cap: usize) {
    if queue.len() == cap {
        queue.pop_front();
    }
    queue.push_back(item);
}

fn dead_digest(obs: &Observation) -> String {
    let mut parts = Vec::with_capacity(obs.transform.len() + obs.velocity.len() + 4);
    for value in obs.transform {
        parts.push(value.to_bits().to_string());
    }
    for value in obs.velocity {
        parts.push(value.to_bits().to_string());
    }
    format!(
        "{}|{}|{}|{}",
        parts.join(","),
        obs.anim_state,
        obs.ui_focus,
        obs.watch_digest
    )
}

/// Quantizes one axis to 0.5 m bins: `floor(v * 2)` as `i32`. Non-finite or out-of-range values
/// are `i32::MIN`.
#[must_use]
pub fn quantize_half_metre(v: f32) -> i32 {
    if !v.is_finite() {
        return i32::MIN;
    }
    let scaled = (v * 2.0).floor();
    if scaled < i32::MIN as f32 || scaled > i32::MAX as f32 {
        i32::MIN
    } else {
        scaled as i32
    }
}

fn progress_metric(obs: &Observation) -> String {
    let mut screens = obs.open_screens.clone();
    screens.sort();
    format!(
        "{},{},{}|{}|{}",
        quantize_half_metre(obs.transform[0]),
        quantize_half_metre(obs.transform[1]),
        quantize_half_metre(obs.transform[2]),
        screens.join(","),
        obs.level_name
    )
}

/// A log line the script-error detector treats as a fault.
///
/// `ERROR` always matches. A lower level matches only when the message contains `panicked` or
/// `assertion failed` (the runtime's panic and assert text). The substring `assert` alone does
/// not match.
#[must_use]
pub fn is_script_log_fault(level: &str, message: &str) -> bool {
    if level == "ERROR" {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("panicked") || lower.contains("assertion failed")
}

/// Why a key-track write was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackWriteError {
    /// An action name was empty, so the target would be `input.` and the parser would refuse it.
    EmptyAction,
}

impl std::fmt::Display for TrackWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyAction => write!(f, "action name is empty"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TrackStep {
    Section(String),
    Wait(u64),
    Press(String),
    Release(String),
}

/// Builds a key track v1 file. The clock is virtual milliseconds: [`KeyTrackWriter::wait`]
/// advances it, and press, release and section do not. Callers that record a stick store one of
/// the eight digital directions; v1 cannot store an intermediate angle.
#[derive(Debug, Clone, Default)]
pub struct KeyTrackWriter {
    steps: Vec<TrackStep>,
    clock_ms: u64,
}

impl KeyTrackWriter {
    /// An empty v1 track. The clock is 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many steps are stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    /// Whether [`KeyTrackWriter::len`] is 0.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Virtual clock, in milliseconds.
    #[must_use]
    pub fn offset_ms(&self) -> u64 {
        self.clock_ms
    }

    /// Starts a section. Later steps stay in it until the next section. The clock does not move.
    pub fn section(&mut self, name: &str) {
        self.steps.push(TrackStep::Section(name.to_string()));
    }

    /// Advances the clock by `millis` and records a `Wait`.
    pub fn wait(&mut self, millis: u64) {
        self.steps.push(TrackStep::Wait(millis));
        self.clock_ms = self.clock_ms.saturating_add(millis);
    }

    /// Records `Press` of `input.<action>`. The clock does not move.
    ///
    /// # Errors
    ///
    /// [`TrackWriteError::EmptyAction`] when `action` is empty.
    pub fn press_action(&mut self, action: &str) -> Result<(), TrackWriteError> {
        self.steps.push(TrackStep::Press(target_for(action)?));
        Ok(())
    }

    /// Records `Release` of `input.<action>`. The clock does not move.
    ///
    /// # Errors
    ///
    /// [`TrackWriteError::EmptyAction`] when `action` is empty.
    pub fn release_action(&mut self, action: &str) -> Result<(), TrackWriteError> {
        self.steps.push(TrackStep::Release(target_for(action)?));
        Ok(())
    }

    /// Pretty RON that key track v1 parses (`format_version: 1`).
    #[must_use]
    pub fn to_ron(&self) -> String {
        let mut body = String::from("(\n    format_version: 1,\n    steps: [");
        if self.steps.is_empty() {
            body.push_str("],\n)\n");
            return body;
        }
        body.push('\n');
        for step in &self.steps {
            body.push_str("        ");
            match step {
                TrackStep::Section(name) => {
                    body.push_str("Section(name: ");
                    body.push_str(&ron_string(name));
                    body.push(')');
                }
                TrackStep::Wait(millis) => {
                    body.push_str("Wait(millis: ");
                    body.push_str(&millis.to_string());
                    body.push(')');
                }
                TrackStep::Press(target) => {
                    body.push_str("Press(target: ");
                    body.push_str(&ron_string(target));
                    body.push(')');
                }
                TrackStep::Release(target) => {
                    body.push_str("Release(target: ");
                    body.push_str(&ron_string(target));
                    body.push(')');
                }
            }
            body.push_str(",\n");
        }
        body.push_str("    ],\n)\n");
        body
    }

    /// Writes [`KeyTrackWriter::to_ron`] to `path` by writing a sibling temp file and renaming it.
    ///
    /// # Errors
    ///
    /// The temp write or the rename failed. A failed rename removes the temp file.
    pub fn write_atomic(&self, path: &Path) -> io::Result<()> {
        let text = self.to_ron();
        let tmp = temp_beside(path);
        fs::write(&tmp, text.as_bytes())?;
        match fs::rename(&tmp, path) {
            Ok(()) => Ok(()),
            Err(err) => {
                if path.exists() {
                    fs::remove_file(path)?;
                    match fs::rename(&tmp, path) {
                        Ok(()) => Ok(()),
                        Err(second) => {
                            let _ = fs::remove_file(&tmp);
                            Err(second)
                        }
                    }
                } else {
                    let _ = fs::remove_file(&tmp);
                    Err(err)
                }
            }
        }
    }
}

fn target_for(action: &str) -> Result<String, TrackWriteError> {
    if action.is_empty() {
        return Err(TrackWriteError::EmptyAction);
    }
    Ok(format!("input.{action}"))
}

fn ron_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn temp_beside(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arm(kind: &str, params: DetectParams) -> PlayDetect {
        let mut detect = PlayDetect::default();
        detect.set_enabled(&[kind], params).expect("kind");
        detect
    }

    fn params_window(window: u32) -> DetectParams {
        DetectParams {
            window_frames: window,
            stall_frames: 3,
            input_frames: 5,
            ..DetectParams::default()
        }
    }

    #[test]
    fn dead_control_fires_once_when_nothing_changes() {
        let mut detect = arm(KIND_DEAD_CONTROL, params_window(2));
        let mut obs = Observation {
            frame: 10,
            tick: 10,
            ..Observation::default()
        };
        assert!(detect.step(&obs).is_empty());
        obs.frame = 11;
        obs.tick = 11;
        obs.triggered_actions = vec!["interact".into()];
        assert!(detect.step(&obs).is_empty(), "the window is still open");
        obs.frame = 12;
        obs.tick = 12;
        obs.triggered_actions.clear();
        assert!(detect.step(&obs).is_empty());
        obs.frame = 13;
        obs.tick = 13;
        let found = detect.step(&obs);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, KIND_DEAD_CONTROL);
        assert_eq!(found[0].frame, 13);
        assert_eq!(found[0].subject, FindingSubject::Action("interact".into()));
        assert!(found[0].text.contains("frame 11"));
        assert!(found[0].text.contains("2 frames"));
        obs.frame = 14;
        assert!(detect.step(&obs).is_empty(), "the episode already fired");
    }

    #[test]
    fn dead_control_closes_when_the_digest_or_an_effect_changes() {
        let mut detect = arm(KIND_DEAD_CONTROL, params_window(2));
        let mut obs = Observation::default();
        let _ = detect.step(&obs);
        obs.frame = 1;
        obs.triggered_actions = vec!["interact".into()];
        obs.transform[0] = 1.0;
        assert!(detect.step(&obs).is_empty(), "a same-step move is not dead");
        obs.frame = 5;
        obs.transform[0] = 1.0;
        obs.triggered_actions.clear();
        assert!(detect.step(&obs).is_empty());

        let mut detect = arm(KIND_DEAD_CONTROL, params_window(1));
        let mut obs = Observation::default();
        let _ = detect.step(&obs);
        obs.frame = 1;
        obs.triggered_actions = vec!["use".into()];
        let _ = detect.step(&obs);
        obs.frame = 2;
        obs.triggered_actions.clear();
        obs.effects = vec!["use".into()];
        assert!(detect.step(&obs).is_empty(), "a reported write closes the watch");
    }

    #[test]
    fn ignored_actions_and_a_second_trigger_do_not_restart_the_window() {
        let params = DetectParams {
            window_frames: 2,
            ignore_actions: vec!["look".into()],
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_DEAD_CONTROL, params);
        let mut obs = Observation::default();
        let _ = detect.step(&obs);
        obs.frame = 4;
        obs.triggered_actions = vec!["look".into(), "interact".into()];
        let _ = detect.step(&obs);
        obs.frame = 5;
        obs.triggered_actions = vec!["interact".into()];
        let _ = detect.step(&obs);
        obs.frame = 6;
        obs.triggered_actions.clear();
        let found = detect.step(&obs);
        assert_eq!(found.len(), 1);
        assert!(found[0].text.contains("frame 4"));
    }

    #[test]
    fn soft_lock_fires_once_per_stall_and_resets_when_the_metric_changes() {
        let params = DetectParams {
            stall_frames: 3,
            input_frames: 5,
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_SOFT_LOCK, params);
        let mut obs = Observation {
            triggered_actions: vec!["move".into()],
            level_name: "level-a".into(),
            ..Observation::default()
        };
        assert!(detect.step(&obs).is_empty());
        obs.triggered_actions.clear();
        obs.frame = 1;
        assert!(detect.step(&obs).is_empty());
        obs.frame = 2;
        let found = detect.step(&obs);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, KIND_SOFT_LOCK);
        obs.frame = 3;
        assert!(detect.step(&obs).is_empty(), "one finding per stall");
        obs.frame = 4;
        obs.transform[0] = 1.0;
        assert!(detect.step(&obs).is_empty(), "the metric moved");
        obs.frame = 5;
        obs.triggered_actions = vec!["move".into()];
        let _ = detect.step(&obs);
        obs.frame = 6;
        obs.triggered_actions.clear();
        let again = detect.step(&obs);
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn soft_lock_uses_the_named_metric_snapshot() {
        let params = DetectParams {
            stall_frames: 2,
            input_frames: 4,
            metric: Some("Quest.stage".into()),
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_SOFT_LOCK, params);
        let mut obs = Observation {
            triggered_actions: vec!["use".into()],
            custom_metric: Some("1".into()),
            transform: [9.0; 10],
            ..Observation::default()
        };
        let _ = detect.step(&obs);
        obs.frame = 1;
        obs.triggered_actions.clear();
        obs.transform = [0.0; 10];
        let found = detect.step(&obs);
        assert_eq!(found.len(), 1, "position is not the metric when a name is set");
    }

    #[test]
    fn quantize_bins_are_half_metres() {
        assert_eq!(quantize_half_metre(0.49), 0);
        assert_eq!(quantize_half_metre(0.5), 1);
        assert_eq!(quantize_half_metre(-0.1), -1);
        assert_eq!(quantize_half_metre(f32::NAN), i32::MIN);
        assert_eq!(quantize_half_metre(f32::INFINITY), i32::MIN);
    }

    #[test]
    fn script_errors_are_one_finding_per_new_fault() {
        let mut detect = arm(KIND_SCRIPT_ERROR, DetectParams::default());
        detect.note_script_error("mod", "boom");
        let obs = Observation::default();
        let found = detect.step(&obs);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, KIND_SCRIPT_ERROR);
        detect.note_script_error("mod", "boom");
        assert!(detect.step(&obs).is_empty());
        let obs = Observation {
            script_faults: vec![ScriptFault {
                source: "log".into(),
                text: "assertion failed: door".into(),
            }],
            ..Observation::default()
        };
        let second = detect.step(&obs);
        assert_eq!(second.len(), 1);
        assert!(second[0].text.contains("assertion failed"));
    }

    #[test]
    fn log_classification_matches_error_panic_and_assert_lines() {
        assert!(is_script_log_fault("ERROR", "saved"));
        assert!(is_script_log_fault("WARN", "thread panicked at door"));
        assert!(is_script_log_fault("INFO", "assertion failed: open"));
        assert!(!is_script_log_fault("INFO", "reasserted the flag"));
        assert!(!is_script_log_fault("WARN", "panic button armed"));
    }

    #[test]
    fn silent_audio_fires_once_per_silent_episode() {
        let params = DetectParams {
            window_frames: 2,
            min_db: -60.0,
            expect_audio: vec!["boom".into()],
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_SILENT_AUDIO, params);
        let mut obs = Observation {
            audio: vec![AudioObs {
                id: "boom".into(),
                voices: 0,
                peak_db: None,
                play_requested: true,
            }],
            ..Observation::default()
        };
        assert!(detect.step(&obs).is_empty());
        obs.frame = 2;
        obs.audio[0].play_requested = false;
        let found = detect.step(&obs);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].subject, FindingSubject::Emitter("boom".into()));
        obs.frame = 3;
        assert!(detect.step(&obs).is_empty());
        obs.frame = 4;
        obs.audio[0].voices = 1;
        obs.audio[0].peak_db = Some(-12.0);
        assert!(detect.step(&obs).is_empty(), "audible resets the episode");
        obs.frame = 5;
        obs.audio[0].voices = 0;
        obs.audio[0].peak_db = None;
        obs.audio[0].play_requested = true;
        let _ = detect.step(&obs);
        obs.frame = 7;
        obs.audio[0].play_requested = false;
        assert_eq!(detect.step(&obs).len(), 1);
    }

    #[test]
    fn a_quiet_voice_is_silent_and_a_loud_one_is_not() {
        let params = DetectParams {
            window_frames: 0,
            min_db: -60.0,
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_SILENT_AUDIO, params);
        let quiet = Observation {
            audio: vec![AudioObs {
                id: "bed".into(),
                voices: 1,
                peak_db: Some(-80.0),
                play_requested: true,
            }],
            ..Observation::default()
        };
        assert_eq!(detect.step(&quiet).len(), 1);
        let loud = Observation {
            frame: 1,
            audio: vec![AudioObs {
                id: "bed".into(),
                voices: 1,
                peak_db: Some(-12.0),
                play_requested: true,
            }],
            ..Observation::default()
        };
        assert!(detect.step(&loud).is_empty());
    }

    #[test]
    fn capture_is_one_per_kind_per_gap() {
        let params = DetectParams {
            window_frames: 0,
            capture: true,
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_DEAD_CONTROL, params);
        let mut obs = Observation::default();
        let _ = detect.step(&obs);
        obs.frame = 1;
        obs.triggered_actions = vec!["use".into()];
        let first = detect.step(&obs);
        assert!(first[0].wants_capture);
        assert!(detect.attach_screenshot(first[0].seq, "shot-a.png"));
        obs.frame = 2;
        obs.triggered_actions.clear();
        obs.transform[0] = 1.0;
        let _ = detect.step(&obs);
        obs.frame = 3;
        obs.triggered_actions = vec!["use".into()];
        let second = detect.step(&obs);
        assert!(!second[0].wants_capture, "inside the 600 frame gap");
        obs.frame = 3 + CAPTURE_GAP_FRAMES;
        obs.triggered_actions.clear();
        obs.transform[0] = 2.0;
        let _ = detect.step(&obs);
        obs.frame = 4 + CAPTURE_GAP_FRAMES;
        obs.triggered_actions = vec!["use".into()];
        let third = detect.step(&obs);
        assert!(third[0].wants_capture);
    }

    #[test]
    fn disarm_keeps_findings_and_since_seq_filters() {
        let mut detect = arm(KIND_SCRIPT_ERROR, DetectParams::default());
        detect.note_script_error("mod", "a");
        let _ = detect.step(&Observation::default());
        detect.note_script_error("mod", "b");
        let obs = Observation {
            frame: 1,
            ..Observation::default()
        };
        let _ = detect.step(&obs);
        detect.disarm();
        assert!(!detect.is_armed());
        let all = detect.findings_since(0);
        assert_eq!(all.len(), 2);
        assert_eq!(detect.findings_since(all[0].seq).len(), 1);
        detect.note_script_error("mod", "c");
        assert!(detect.step(&obs).is_empty(), "disarmed steps do not record");
        detect
            .set_enabled(&[KIND_SCRIPT_ERROR], DetectParams::default())
            .expect("rearm");
        detect.note_script_error("mod", "c");
        let more = detect.step(&obs);
        assert_eq!(more.len(), 1);
        assert_eq!(more[0].seq, 3);
    }

    #[test]
    fn unknown_kind_arms_nothing() {
        let mut detect = PlayDetect::default();
        let err = detect
            .set_enabled(&["dead_control", "nope"], DetectParams::default())
            .expect_err("unknown");
        assert_eq!(err.code(), "detect_unknown_kind");
        assert!(!detect.is_armed());
        assert!(detect.findings_since(0).is_empty());
    }

    #[test]
    fn track_offset_comes_from_the_recording_clock() {
        let mut detect = arm(KIND_SCRIPT_ERROR, DetectParams::default());
        detect.set_recording(Some(40));
        detect.note_script_error("mod", "x");
        let found = detect.step(&Observation::default());
        assert_eq!(found[0].track_offset_ms, Some(40));
        detect.set_recording(None);
        detect.note_script_error("mod", "y");
        let obs = Observation {
            frame: 1,
            ..Observation::default()
        };
        let cleared = detect.step(&obs);
        assert_eq!(cleared[0].track_offset_ms, None);
    }

    #[test]
    fn the_same_samples_twice_match() {
        let run = || {
            let mut detect = arm(KIND_DEAD_CONTROL, params_window(1));
            let mut obs = Observation::default();
            let _ = detect.step(&obs);
            obs.frame = 2;
            obs.tick = 2;
            obs.triggered_actions = vec!["jump".into()];
            let _ = detect.step(&obs);
            obs.frame = 3;
            obs.tick = 3;
            obs.triggered_actions.clear();
            detect.step(&obs)
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn key_track_ron_matches_v1_and_writes_atomically() {
        let mut writer = KeyTrackWriter::new();
        writer.section("go");
        writer.press_action("jump").expect("press");
        writer.wait(16);
        writer.release_action("jump").expect("release");
        assert_eq!(writer.offset_ms(), 16);
        let ron = writer.to_ron();
        assert_eq!(
            ron,
            "(\n    format_version: 1,\n    steps: [\n        Section(name: \"go\"),\n        Press(target: \"input.jump\"),\n        Wait(millis: 16),\n        Release(target: \"input.jump\"),\n    ],\n)\n"
        );
        assert!(writer.press_action("").is_err());
        let dir = regia_test_utils::unique_temp_dir("play-detect-track");
        let path = dir.join("go.track.ron");
        writer.write_atomic(&path).expect("write");
        let text = fs::read_to_string(&path).expect("read");
        assert_eq!(text, ron);
        writer.write_atomic(&path).expect("replace");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_writers_with_the_same_edges_match() {
        let build = || {
            let mut writer = KeyTrackWriter::new();
            writer.section("door");
            writer.press_action("interact").expect("press");
            writer.wait(30);
            writer.release_action("interact").expect("release");
            writer.to_ron()
        };
        assert_eq!(build(), build());
    }

    /// Emitters that despawn while silent leave a watch nothing visits again.
    #[test]
    fn watches_of_emitters_that_went_away_are_bounded() {
        let params = DetectParams {
            window_frames: 2,
            ..DetectParams::default()
        };
        let mut detect = arm(KIND_SILENT_AUDIO, params);
        let row = |id: String| AudioObs {
            id,
            voices: 0,
            peak_db: None,
            play_requested: true,
        };
        let count = 4096 + 500;
        for i in 0..count {
            let obs = Observation {
                frame: i,
                audio: vec![row("bed".into()), row(format!("e{i:05}"))],
                ..Observation::default()
            };
            let _ = detect.step(&obs);
        }
        assert_eq!(detect.audio.len(), 4096);
        assert!(detect.audio.contains_key("bed"), "a watch still observed stays");
        assert!(
            detect.audio.contains_key(&format!("e{:05}", count - 1)),
            "the newest stays"
        );
        assert!(!detect.audio.contains_key("e00000"), "the oldest goes first");
    }
}
