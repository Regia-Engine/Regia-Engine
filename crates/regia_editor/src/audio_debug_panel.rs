// SPDX-License-Identifier: MPL-2.0
//! The session-analysis section of the audio mixer dock (`book/agents/audio-debug.md`, ADR-13425):
//! while capture is on it records a start/stop event log of every voice on a scrubbable timeline,
//! mutes or solos the voices a text filter selects (through `regia_audio`'s debug mute, which never
//! touches authored volumes), and shows the final mix as an oscilloscope, a band spectrum and a
//! loudness history. During play it analyzes the play world's `Audio`, otherwise the edit world's.
//!
//! Capture off costs nothing per frame: the pump returns before touching `Audio`, the analysis tap
//! is off and no voice is debug-muted. The session (log, cursor, filter, mode) is view state of a
//! listening test, not document data, so none of it is an undo step.
//!
//! The UI and `editor.audio_debug_set` write the settings into [`AudioDebugPanel`]; [`pump`]
//! (called from the mixer dock's pump every editor frame) applies them, so a section drawn twice in
//! one egui frame never applies anything twice.

pub mod analysis;

use std::collections::{BTreeSet, VecDeque};
use std::time::Instant;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_audio::{
    Audio, ProgramLoudness, SoundInstanceId, VoiceInfo, VoiceLifecycleEvent, VoiceLifecycleKind,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use self::analysis::{AudioEvent, Band, EventKind, SpectrumScratch};
use crate::data_panels::{PanelError, opt_bool, opt_f32};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/audio-debug.md";

/// Most events the log keeps (the oldest drop first).
pub const EVENT_CAP: usize = 4096;
/// Final-mix samples the oscilloscope shows and the spectrum transforms (a power of two).
pub const SCOPE_LEN: usize = 1024;
/// Spectrum bands, log-spaced from 20 Hz to Nyquist.
pub const BANDS: usize = 48;
/// Loudness history points kept (one per [`LOUDNESS_STEP`]: one minute).
pub const LOUDNESS_CAP: usize = 600;
/// Seconds between loudness history points.
pub const LOUDNESS_STEP: f64 = 0.1;
/// Longest filter accepted, bytes.
pub const FILTER_MAX: usize = 256;

/// What the filter does to the voices it selects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterMode {
    /// Every voice sounds; the filter only highlights.
    #[default]
    Off,
    /// The voices the filter selects are silenced.
    Mute,
    /// Only the voices the filter selects sound.
    Solo,
}

impl FilterMode {
    /// The name the agent surface uses (`off`, `mute`, `solo`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Mute => "mute",
            Self::Solo => "solo",
        }
    }

    /// The mode named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "mute" => Some(Self::Mute),
            "solo" => Some(Self::Solo),
            _ => None,
        }
    }

    /// True when this mode silences `voice` under `filter`.
    #[must_use]
    pub fn silences(self, filter: &str, voice: &VoiceInfo) -> bool {
        match self {
            Self::Off => false,
            Self::Mute => analysis::matches(filter, voice),
            Self::Solo => !analysis::matches(filter, voice),
        }
    }
}

/// Which world the section analyzes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    /// Nothing pumped yet, or the world has no `Audio`.
    #[default]
    None,
    /// The edit world.
    Edit,
    /// The play world.
    Play,
}

impl Source {
    /// The name the agent surface reports.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Edit => "edit",
            Self::Play => "play",
        }
    }
}

/// The session-analysis state (an editor resource; settings plus the recorded session).
#[derive(Resource, Debug, Default)]
pub struct AudioDebugPanel {
    /// Recording on: the pump analyzes the world each frame.
    pub capture: bool,
    /// The voice filter (whitespace-separated terms, see [`analysis::matches`]).
    pub filter: String,
    /// What the filter does.
    pub mode: FilterMode,
    /// The scrub cursor in session seconds (`None`: follow live).
    pub cursor: Option<f64>,
    clear_requested: bool,
    clock: Option<Instant>,
    origin: f64,
    now: f64,
    recording: bool,
    source: Source,
    events: VecDeque<AudioEvent>,
    events_total: u64,
    events_dropped: u64,
    voices: Vec<VoiceInfo>,
    applied: BTreeSet<u64>,
    tap_on: bool,
    event_log_on: bool,
    loudness_owned: bool,
    event_scratch: Vec<VoiceLifecycleEvent>,
    scratch: Vec<f32>,
    scope: VecDeque<f32>,
    sample_rate: u32,
    dropped: u64,
    spectrum: Vec<Band>,
    spectrum_dirty: bool,
    fft: SpectrumScratch,
    program: ProgramLoudness,
    loudness: VecDeque<(f64, f32, f32)>,
}

impl AudioDebugPanel {
    /// Drops the retained session (log, scope, loudness history) immediately. The next capture
    /// update starts its new clock.
    pub fn request_clear(&mut self) {
        let _span = tracing::trace_span!(target: "regia_editor", "audio_debug_clear").entered();
        self.reset_session(self.origin + self.now);
        self.now = 0.0;
        self.clear_requested = true;
    }

    /// Session seconds of the last pump.
    #[must_use]
    pub fn now_secs(&self) -> f64 {
        self.now
    }

    /// The world analyzed by the last pump.
    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    /// The event log, oldest first.
    #[must_use]
    pub fn events(&self) -> &VecDeque<AudioEvent> {
        &self.events
    }

    /// Voice lifecycle events dropped by the bounded source ring when the editor fell behind.
    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.events_dropped
    }

    /// The live voices of the last pump, by id, `debug_muted` as this section applied it.
    #[must_use]
    pub fn voices(&self) -> &[VoiceInfo] {
        &self.voices
    }

    /// The last [`SCOPE_LEN`] final-mix samples.
    #[must_use]
    pub fn scope(&self) -> &VecDeque<f32> {
        &self.scope
    }

    /// The band spectrum of the scope samples (empty before a full block arrived).
    #[must_use]
    pub fn spectrum(&self) -> &[Band] {
        &self.spectrum
    }

    /// The program loudness of the last pump.
    #[must_use]
    pub fn program(&self) -> ProgramLoudness {
        self.program
    }

    /// `(session seconds, momentary LUFS, short-term LUFS)` points, oldest first.
    #[must_use]
    pub fn loudness_history(&self) -> &VecDeque<(f64, f32, f32)> {
        &self.loudness
    }

    /// The voices alive at session second `t`, rebuilt from the log (each one's start event).
    #[must_use]
    pub fn alive_at(&self, t: f64) -> Vec<&AudioEvent> {
        let mut alive: Vec<&AudioEvent> = Vec::new();
        for e in self.events.iter().take_while(|e| e.t <= t) {
            match e.kind {
                EventKind::Start => alive.push(e),
                EventKind::Stop => alive.retain(|s| s.voice != e.voice),
            }
        }
        alive
    }

    fn reset_session(&mut self, now: f64) {
        self.origin = now;
        self.events.clear();
        self.events_total = 0;
        self.events_dropped = 0;
        self.voices.clear();
        self.scope.clear();
        self.spectrum.clear();
        self.loudness.clear();
        self.dropped = 0;
        self.cursor = None;
    }

    /// Lifts this section's mutes and turns its taps off in `audio`.
    fn release(&mut self, audio: &mut Audio) {
        for id in std::mem::take(&mut self.applied) {
            audio.set_voice_debug_mute(SoundInstanceId(id), false);
        }
        if self.tap_on {
            audio.set_analysis_tap(false);
            self.tap_on = false;
        }
        if self.event_log_on {
            audio.set_voice_event_log(false);
            self.event_log_on = false;
        }
        if self.loudness_owned {
            audio.set_program_loudness_enabled(false);
            self.loudness_owned = false;
        }
    }

    fn push_event(&mut self, event: AudioEvent) {
        if self.events.len() == EVENT_CAP {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    /// One frame of analysis of `world` at absolute session clock `now`.
    fn step(&mut self, world: &mut World, source: Source, now: f64) {
        let Some(mut audio) = world.get_resource_mut::<Audio>() else {
            self.source = Source::None;
            self.voices.clear();
            self.applied.clear();
            self.tap_on = false;
            self.event_log_on = false;
            self.loudness_owned = false;
            return;
        };
        if !self.capture {
            self.release(&mut audio);
            self.recording = false;
            return;
        }
        // Consume the request on a new capture too, before the condition can short-circuit.
        let clear_requested = std::mem::take(&mut self.clear_requested);
        let starting_session = !self.recording || clear_requested;
        if starting_session {
            self.reset_session(now);
            self.recording = true;
            audio.set_voice_event_log(true);
            self.event_log_on = true;
        }
        self.source = source;
        let t = now - self.origin;
        self.now = t;
        if !self.tap_on {
            audio.set_analysis_tap(true);
            self.tap_on = true;
        }
        if !audio.program_loudness().enabled {
            audio.set_program_loudness_enabled(true);
            self.loudness_owned = true;
        }

        // Event log: drain source-captured lifecycle transitions so voices that start and end
        // within one editor frame, exact causal order, and bounded overflow are all preserved.
        let mut list = if starting_session {
            let mut list = audio.voice_list();
            list.sort_by_key(|v| v.id.0);
            let mut fresh = Vec::new();
            analysis::diff_voices(t, &[], &list, &mut fresh);
            self.events_total += fresh.len() as u64;
            for e in fresh {
                self.push_event(e);
            }
            list
        } else if self.event_log_on && audio.voice_event_log_enabled() {
            self.event_scratch.clear();
            let batch = audio.drain_voice_events(&mut self.event_scratch);
            self.events_dropped += batch.dropped_events;
            self.events_total += batch.dropped_events + self.event_scratch.len() as u64;
            let mut drained = std::mem::take(&mut self.event_scratch);
            for ev in drained.drain(..) {
                let kind = match ev.kind {
                    VoiceLifecycleKind::Start => EventKind::Start,
                    VoiceLifecycleKind::Stop => EventKind::Stop,
                };
                self.push_event(AudioEvent {
                    t,
                    kind,
                    voice: ev.id.0,
                    voice_kind: ev.voice_kind,
                    bus: ev.bus,
                    cue: ev.cue,
                    label: ev.label,
                });
            }
            self.event_scratch = drained;
            let mut list = audio.voice_list();
            list.sort_by_key(|v| v.id.0);
            list
        } else {
            audio.set_voice_event_log(true);
            self.event_log_on = true;
            let mut list = audio.voice_list();
            list.sort_by_key(|v| v.id.0);
            let mut fresh = Vec::new();
            analysis::diff_voices(t, &self.voices, &list, &mut fresh);
            self.events_total += fresh.len() as u64;
            for e in fresh {
                self.push_event(e);
            }
            list
        };

        // Filter mute / solo: lift what no longer applies, then apply what is new.
        let wanted: BTreeSet<u64> = list
            .iter()
            .filter(|v| self.mode.silences(&self.filter, v))
            .map(|v| v.id.0)
            .collect();
        for id in self.applied.difference(&wanted) {
            audio.set_voice_debug_mute(SoundInstanceId(*id), false);
        }
        for id in wanted.difference(&self.applied) {
            audio.set_voice_debug_mute(SoundInstanceId(*id), true);
        }
        for v in &mut list {
            v.debug_muted = wanted.contains(&v.id.0);
        }
        self.applied = wanted;
        self.voices = list;

        // Oscilloscope and spectrum.
        self.scratch.clear();
        if let Some(batch) = audio.drain_analysis_tap(&mut self.scratch) {
            self.sample_rate = batch.sample_rate;
            self.dropped += batch.dropped_samples;
            let keep = self.scratch.len().min(SCOPE_LEN);
            let excess = (self.scope.len() + keep).saturating_sub(SCOPE_LEN);
            self.scope.drain(..excess);
            self.scope.extend(&self.scratch[self.scratch.len() - keep..]);
            self.spectrum_dirty = keep > 0;
        }
        if self.spectrum_dirty && self.scope.len() == SCOPE_LEN {
            self.spectrum_dirty = false;
            let block = self.scope.make_contiguous();
            analysis::band_spectrum(block, self.sample_rate, BANDS, &mut self.fft, &mut self.spectrum);
        }

        // Loudness history.
        self.program = audio.program_loudness();
        let due = self
            .loudness
            .back()
            .is_none_or(|(last, _, _)| t - last >= LOUDNESS_STEP);
        if due {
            if self.loudness.len() == LOUDNESS_CAP {
                self.loudness.pop_front();
            }
            self.loudness
                .push_back((t, self.program.momentary_lufs, self.program.short_term_lufs));
        }
    }
}

/// Each editor frame: analyzes the play world's `Audio` while a session runs (else the edit
/// world's). Returns at once while capture is off and nothing is left to release.
pub fn pump(edit: &mut World, play: Option<&mut World>) {
    let now = {
        let Some(mut panel) = edit.get_resource_mut::<AudioDebugPanel>() else {
            return;
        };
        if !panel.capture
            && !panel.recording
            && panel.applied.is_empty()
            && !panel.tap_on
            && !panel.event_log_on
        {
            return;
        }
        let clock = *panel.clock.get_or_insert_with(Instant::now);
        clock.elapsed().as_secs_f64()
    };
    pump_at(edit, play, now);
}

/// [`pump`] at a given session clock (seconds since the panel's clock started), for tests.
pub fn pump_at(edit: &mut World, play: Option<&mut World>, now: f64) {
    let _span = tracing::trace_span!(target: "regia_editor", "audio_debug_pump").entered();
    let Some(mut panel) = edit.remove_resource::<AudioDebugPanel>() else {
        return;
    };
    let source = if play.is_some() {
        Source::Play
    } else {
        Source::Edit
    };
    if panel.source != source && panel.recording {
        // A different world: its voice ids are unrelated, so the session restarts. Leaving the
        // edit world for play lifts this section's mutes and taps there first.
        if panel.source == Source::Edit
            && let Some(mut audio) = edit.get_resource_mut::<Audio>()
        {
            panel.release(&mut audio);
        }
        panel.applied.clear();
        panel.tap_on = false;
        panel.event_log_on = false;
        panel.loudness_owned = false;
        panel.recording = false;
    }
    {
        let world: &mut World = match play {
            Some(w) => w,
            None => &mut *edit,
        };
        panel.step(world, source, now);
    }
    edit.insert_resource(panel);
}

/// Seconds shown on the timeline: at least one, and at least the newest event or the clock.
fn timeline_span(panel: &AudioDebugPanel) -> f64 {
    let last = panel.events.back().map_or(0.0, |e| e.t);
    panel.now.max(last).max(1.0)
}

/// The session-analysis section, drawn inside the mixer dock.
pub fn debug_section(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world.get_resource_or_insert_with(AudioDebugPanel::default);
    egui::CollapsingHeader::new(tr!("ed-audio-debug-panel-title", "Session analysis"))
        .id_salt("audio-debug-section")
        .show(ui, |ui| section_body(ui, &mut panel));
}

fn section_body(ui: &mut egui::Ui, panel: &mut AudioDebugPanel) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal(|ui| {
        ui.checkbox(&mut panel.capture, tr!("ed-audio-debug-panel-capture", "Capture"))
            .on_hover_text(tr!(
                "ed-audio-debug-panel-capture-tip",
                "Record voice starts and stops and analyze the final mix (play world while playing)"
            ));
        if ui
            .add(crate::controls::floor_button(
                ui,
                tr!("ed-audio-debug-panel-clear", "Clear"),
            ))
            .clicked()
        {
            panel.request_clear();
        }
        ui.label(
            egui::RichText::new(tr!(
                "ed-audio-debug-panel-counts",
                "{ $voices } voices · { $events } events · { $seconds } s",
                voices = panel.voices.len(),
                events = panel.events_total,
                seconds = format!("{:.1}", panel.now)
            ))
            .small()
            .monospace(),
        );
    });
    if !panel.capture {
        ui.weak(tr!(
            "ed-audio-debug-panel-off",
            "Capture is off: nothing is recorded or analyzed."
        ));
    }

    // Filter.
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-audio-debug-panel-filter", "Filter"));
        let edit = ui
            .add(
                crate::controls::floor_singleline(ui, &mut panel.filter)
                    .desired_width(160.0)
                    .hint_text(tr!("ed-audio-debug-panel-filter-hint", "label, bus, cue or kind")),
            )
            .labelled_by(label.id);
        if edit.changed() && panel.filter.len() > FILTER_MAX {
            let mut cut = FILTER_MAX;
            while !panel.filter.is_char_boundary(cut) {
                cut -= 1;
            }
            panel.filter.truncate(cut);
        }
        for (mode, text) in [
            (FilterMode::Off, tr!("ed-audio-debug-panel-mode-off", "All sound")),
            (
                FilterMode::Mute,
                tr!("ed-audio-debug-panel-mode-mute", "Mute matches"),
            ),
            (
                FilterMode::Solo,
                tr!("ed-audio-debug-panel-mode-solo", "Solo matches"),
            ),
        ] {
            if ui.selectable_label(panel.mode == mode, text).clicked() {
                panel.mode = mode;
            }
        }
    });

    // Timeline with the scrub cursor.
    let span = timeline_span(panel);
    let width = ui.available_width().max(120.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::click_and_drag());
    let timeline_name = tr!("ed-audio-debug-panel-timeline", "Event timeline");
    let cursor_value = panel.cursor.unwrap_or(panel.now);
    response.widget_info(|| egui::WidgetInfo::slider(true, cursor_value, &timeline_name));
    if (response.clicked() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let frac = f64::from(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
        panel.cursor = Some(frac * span);
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, tokens.well);
    let x_of = |t: f64| rect.left() + (t / span).clamp(0.0, 1.0) as f32 * rect.width();
    // One tick per occupied pixel column and kind: at most `EVENT_CAP` events walked.
    let mut last: Option<(i32, EventKind)> = None;
    for e in &panel.events {
        let x = x_of(e.t);
        let key = (x.round() as i32, e.kind);
        if last == Some(key) {
            continue;
        }
        last = Some(key);
        let (color, y0, y1) = match e.kind {
            EventKind::Start => (tokens.accents.ok, rect.top() + 2.0, rect.center().y),
            EventKind::Stop => (tokens.muted, rect.center().y, rect.bottom() - 2.0),
        };
        painter.line_segment([egui::pos2(x, y0), egui::pos2(x, y1)], (1.0, color));
    }
    if let Some(c) = panel.cursor {
        let x = x_of(c);
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            (2.0, tokens.signal),
        );
    }
    ui.horizontal(|ui| {
        let mut cursor = panel.cursor.unwrap_or(panel.now);
        let slider = ui.add(
            egui::Slider::new(&mut cursor, 0.0..=span)
                .suffix(" s")
                .fixed_decimals(2),
        );
        let cursor_name = tr!("ed-audio-debug-panel-cursor", "Cursor");
        let enabled = slider.enabled();
        slider.widget_info(|| egui::WidgetInfo::slider(enabled, cursor, &cursor_name));
        if slider.changed() {
            panel.cursor = Some(cursor);
        }
        if ui
            .selectable_label(panel.cursor.is_none(), tr!("ed-audio-debug-panel-live", "Live"))
            .clicked()
        {
            panel.cursor = None;
        }
    });

    // Event log (virtualized).
    let row_h = ui.text_style_height(&egui::TextStyle::Small) + 2.0;
    ui.label(egui::RichText::new(tr!("ed-audio-debug-panel-events", "Events")).strong());
    let cursor = panel.cursor;
    egui::ScrollArea::vertical()
        .id_salt("audio-debug-events")
        .max_height(row_h * 8.0)
        .stick_to_bottom(cursor.is_none())
        .show_rows(ui, row_h, panel.events.len(), |ui, range| {
            for e in panel.events.range(range) {
                let text = format!(
                    "{:>8.2}  {:<5} #{:<5} {:<11} {:<10} {}",
                    e.t,
                    e.kind.name(),
                    e.voice,
                    e.voice_kind,
                    e.bus,
                    e.cue.as_deref().unwrap_or(&e.label)
                );
                let mut rich = egui::RichText::new(text).small().monospace();
                if cursor.is_some_and(|c| e.t > c) {
                    rich = rich.color(tokens.muted);
                }
                ui.label(rich);
            }
        });

    // Voices: live, or the ones alive at the cursor.
    match panel.cursor {
        None => {
            ui.label(egui::RichText::new(tr!("ed-audio-debug-panel-voices", "Live voices")).strong());
            let filter = panel.filter.clone();
            egui::ScrollArea::vertical()
                .id_salt("audio-debug-voices")
                .max_height(row_h * 8.0)
                .show_rows(ui, row_h, panel.voices.len(), |ui, range| {
                    for v in &panel.voices[range] {
                        let text = format!(
                            "#{:<5} {:<11} {:<10} {:>6.1} dB {} {}",
                            v.id.0,
                            v.kind,
                            v.bus,
                            v.volume_db,
                            if v.real { " " } else { "~" },
                            v.cue.as_deref().unwrap_or(&v.label)
                        );
                        let mut rich = egui::RichText::new(text).small().monospace();
                        if v.debug_muted {
                            rich = rich.color(tokens.muted).strikethrough();
                        } else if !filter.trim().is_empty() && analysis::matches(&filter, v) {
                            rich = rich.color(tokens.signal);
                        }
                        ui.label(rich);
                    }
                });
        }
        Some(c) => {
            let alive = panel.alive_at(c);
            ui.label(
                egui::RichText::new(tr!(
                    "ed-audio-debug-panel-alive-at",
                    "Alive at { $seconds } s: { $count }",
                    seconds = format!("{c:.2}"),
                    count = alive.len()
                ))
                .strong(),
            );
            egui::ScrollArea::vertical()
                .id_salt("audio-debug-alive")
                .max_height(row_h * 8.0)
                .show_rows(ui, row_h, alive.len(), |ui, range| {
                    for e in &alive[range] {
                        ui.label(
                            egui::RichText::new(format!(
                                "#{:<5} {:<11} {:<10} {}",
                                e.voice,
                                e.voice_kind,
                                e.bus,
                                e.cue.as_deref().unwrap_or(&e.label)
                            ))
                            .small()
                            .monospace(),
                        );
                    }
                });
        }
    }

    // Oscilloscope, spectrum and loudness history.
    let plot_w = ((ui.available_width() - 16.0) / 3.0).max(80.0);
    ui.horizontal(|ui| {
        plot_scope(ui, panel, plot_w, &tokens);
        plot_spectrum(ui, panel, plot_w, &tokens);
        plot_loudness(ui, panel, plot_w, &tokens);
    });
    if panel.dropped > 0 {
        ui.weak(tr!(
            "ed-audio-debug-panel-dropped",
            "{ $count } samples dropped (the editor frame fell behind the mixer)",
            count = panel.dropped
        ));
    }
}

/// Allocates a plot area named `name` (a read-only image for screen readers) and fills its well.
fn plot_area(ui: &mut egui::Ui, width: f32, name: &str, tokens: &crate::theme::ThemeTokens) -> egui::Rect {
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(name).small());
        let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 64.0), egui::Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, name));
        ui.painter().rect_filled(rect, 2.0, tokens.well);
        rect
    })
    .inner
}

fn plot_scope(ui: &mut egui::Ui, panel: &AudioDebugPanel, width: f32, tokens: &crate::theme::ThemeTokens) {
    let rect = plot_area(
        ui,
        width,
        &tr!("ed-audio-debug-panel-scope", "Oscilloscope"),
        tokens,
    );
    let n = panel.scope.len();
    if n < 2 {
        return;
    }
    // One point per horizontal point of the plot, not per sample.
    let cols = (rect.width() as usize).clamp(2, n);
    let points: Vec<egui::Pos2> = (0..cols)
        .map(|c| {
            let i = c * (n - 1) / (cols - 1);
            let s = panel.scope[i].clamp(-1.0, 1.0);
            egui::pos2(
                rect.left() + rect.width() * c as f32 / (cols - 1) as f32,
                rect.center().y - s * rect.height() * 0.5,
            )
        })
        .collect();
    ui.painter_at(rect)
        .add(egui::Shape::line(points, (1.0, tokens.accents.ok)));
}

fn plot_spectrum(ui: &mut egui::Ui, panel: &AudioDebugPanel, width: f32, tokens: &crate::theme::ThemeTokens) {
    let rect = plot_area(
        ui,
        width,
        &tr!("ed-audio-debug-panel-spectrum", "Spectrum"),
        tokens,
    );
    let n = panel.spectrum.len();
    if n == 0 {
        return;
    }
    let painter = ui.painter_at(rect);
    let bar_w = rect.width() / n as f32;
    for (i, band) in panel.spectrum.iter().enumerate() {
        let frac = ((band.db + 100.0) / 100.0).clamp(0.0, 1.0);
        if frac <= 0.0 {
            continue;
        }
        let x0 = rect.left() + bar_w * i as f32;
        let bar = egui::Rect::from_min_max(
            egui::pos2(x0, rect.bottom() - rect.height() * frac),
            egui::pos2(x0 + (bar_w - 1.0).max(1.0), rect.bottom()),
        );
        painter.rect_filled(bar, 0.0, tokens.signal);
    }
}

fn plot_loudness(ui: &mut egui::Ui, panel: &AudioDebugPanel, width: f32, tokens: &crate::theme::ThemeTokens) {
    let rect = plot_area(
        ui,
        width,
        &tr!("ed-audio-debug-panel-loudness", "Loudness (M, S)"),
        tokens,
    );
    let n = panel.loudness.len();
    if n < 2 {
        return;
    }
    let painter = ui.painter_at(rect);
    let y_of = |lufs: f32| {
        let v = if lufs.is_finite() { lufs } else { -60.0 };
        rect.bottom() - ((v + 60.0) / 60.0).clamp(0.0, 1.0) * rect.height()
    };
    let x_of = |i: usize| rect.left() + rect.width() * i as f32 / (LOUDNESS_CAP - 1) as f32;
    let offset = LOUDNESS_CAP - n;
    let momentary: Vec<egui::Pos2> = panel
        .loudness
        .iter()
        .enumerate()
        .map(|(i, (_, m, _))| egui::pos2(x_of(offset + i), y_of(*m)))
        .collect();
    let short: Vec<egui::Pos2> = panel
        .loudness
        .iter()
        .enumerate()
        .map(|(i, (_, _, s))| egui::pos2(x_of(offset + i), y_of(*s)))
        .collect();
    painter.add(egui::Shape::line(momentary, (1.0, tokens.muted)));
    painter.add(egui::Shape::line(short, (1.5, tokens.warn)));
}

// ---- agent surface ----

fn err(code: &str, message: impl Into<String>) -> RpcError {
    PanelError::new(&format!("audio_debug_{code}"), message).rpc(HINT)
}

/// The error codes of `editor.audio_debug_*`.
pub const ERROR_CODES: &[&str] = &["audio_debug_bad_mode", "audio_debug_bad_value"];

fn lufs_json(v: f32) -> Value {
    if v.is_finite() { json!(v) } else { Value::Null }
}

fn voice_json(v: &VoiceInfo, filter: &str) -> Value {
    json!({
        "id": v.id.0,
        "kind": v.kind,
        "bus": v.bus,
        "cue": v.cue,
        "label": v.label,
        "volume_db": v.volume_db,
        "real": v.real,
        "age_secs": v.age_secs,
        "debug_muted": v.debug_muted,
        "matches": analysis::matches(filter, v),
    })
}

fn event_json(e: &AudioEvent) -> Value {
    json!({
        "t": e.t,
        "kind": e.kind.name(),
        "voice": e.voice,
        "voice_kind": e.voice_kind,
        "bus": e.bus,
        "cue": e.cue,
        "label": e.label,
    })
}

/// The `editor.audio_debug_get` result for `panel`; `events` caps the newest events returned.
#[must_use]
pub fn state_json(panel: &AudioDebugPanel, events: usize, at: Option<f64>) -> Value {
    let (peak, rms) = analysis::peak_rms(panel.scope.iter().copied());
    let at = at.or(panel.cursor);
    let skip = panel.events.len().saturating_sub(events);
    json!({
        "capture": panel.capture,
        "source": panel.source.name(),
        "now_secs": panel.now,
        "cursor_secs": panel.cursor,
        "filter": panel.filter,
        "mode": panel.mode.name(),
        "sample_rate": panel.sample_rate,
        "dropped_samples": panel.dropped,
        "voices": panel.voices.iter().map(|v| voice_json(v, &panel.filter)).collect::<Vec<_>>(),
        "muted_voices": panel.applied.iter().collect::<Vec<_>>(),
        "events_total": panel.events_total,
        "dropped_events": panel.events_dropped,
        "events": panel.events.iter().skip(skip).map(event_json).collect::<Vec<_>>(),
        "alive_at": at.map(|t| json!({
            "t": t,
            "voices": panel.alive_at(t).into_iter().map(event_json).collect::<Vec<_>>(),
        })),
        "scope": { "samples": panel.scope.len(), "peak": peak, "rms": rms },
        "spectrum": panel.spectrum.iter().map(|b| json!({ "hz": b.hz, "db": b.db })).collect::<Vec<_>>(),
        "loudness": {
            "momentary_lufs": lufs_json(panel.program.momentary_lufs),
            "short_term_lufs": lufs_json(panel.program.short_term_lufs),
            "integrated_lufs": lufs_json(panel.program.integrated_lufs),
            "true_peak_db": lufs_json(panel.program.true_peak_db),
            "history": panel.loudness.iter()
                .map(|(t, m, s)| json!([t, lufs_json(*m), lufs_json(*s)]))
                .collect::<Vec<_>>(),
        },
    })
}

fn playing(world: &World) -> bool {
    world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|s| s.mode.is_some())
}

fn debug_get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let events = match params.get("events") {
        None | Some(Value::Null) => 200,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| err("bad_value", "`events` must be a whole number"))?
            .min(EVENT_CAP as u64) as usize,
    };
    let at = opt_f32(params, "at")?.map(f64::from);
    world.get_resource_or_insert_with(AudioDebugPanel::default);
    // Outside play the edit world is analyzed now, so the answer is fresh.
    if !playing(world) {
        pump(world, None);
    }
    let panel = world.resource::<AudioDebugPanel>();
    Ok(state_json(panel, events, at))
}

fn debug_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let capture = opt_bool(params, "capture")?;
    let clear = opt_bool(params, "clear")?.unwrap_or(false);
    let filter = match params.get("filter") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= FILTER_MAX => Some(s.clone()),
        Some(Value::String(_)) => {
            return Err(err(
                "bad_value",
                format!("`filter` is longer than {FILTER_MAX} bytes"),
            ));
        }
        Some(_) => return Err(err("bad_value", "`filter` must be a string")),
    };
    let mode = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(
            FilterMode::parse(s)
                .ok_or_else(|| err("bad_mode", format!("unknown mode `{s}` (off, mute or solo)")))?,
        ),
        Some(_) => return Err(err("bad_mode", "`mode` must be off, mute or solo")),
    };
    // `cursor_secs`: a number scrubs, null returns to live, absent leaves it.
    let cursor = match params.get("cursor_secs") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => Some(Some(
            v.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .ok_or_else(|| err("bad_value", "`cursor_secs` must be a number >= 0 or null"))?,
        )),
    };
    let mut panel = world.get_resource_or_insert_with(AudioDebugPanel::default);
    if let Some(c) = capture {
        panel.capture = c;
    }
    if let Some(f) = filter {
        panel.filter = f;
    }
    if let Some(m) = mode {
        panel.mode = m;
    }
    if let Some(c) = cursor {
        panel.cursor = c;
    }
    if clear {
        panel.request_clear();
    }
    if !playing(world) {
        pump(world, None);
    }
    let panel = world.resource::<AudioDebugPanel>();
    Ok(state_json(panel, 0, None))
}

const GET_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "events",
        kind: "integer",
        required: false,
        description: "Newest events to return (default 200, at most 4096).",
    },
    ParamSchema {
        name: "at",
        kind: "number",
        required: false,
        description: "Session second to rebuild the alive-voice list at (default: the cursor).",
    },
];

const SET_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "capture",
        kind: "boolean",
        required: false,
        description: "Start (a new session) or stop recording; stopping lifts every mute it applied.",
    },
    ParamSchema {
        name: "filter",
        kind: "string",
        required: false,
        description: "Whitespace-separated terms; a voice matches when any term is in its label, bus, cue or kind.",
    },
    ParamSchema {
        name: "mode",
        kind: "string",
        required: false,
        description: "off (every voice sounds), mute (silence matches) or solo (silence the rest).",
    },
    ParamSchema {
        name: "cursor_secs",
        kind: "number",
        required: false,
        description: "Scrub the timeline to this session second; null follows live.",
    },
    ParamSchema {
        name: "clear",
        kind: "boolean",
        required: false,
        description: "Drop the recorded session and restart its clock.",
    },
];

const STATE: &str = "{ capture, source, now_secs, cursor_secs, filter, mode, sample_rate, dropped_samples, \
    voices: [{ id, kind, bus, cue, label, volume_db, real, age_secs, debug_muted, matches }], muted_voices, \
    events_total, dropped_events, events: [{ t, kind, voice, voice_kind, bus, cue, label }], alive_at: { t, voices } | null, \
    scope: { samples, peak, rms }, spectrum: [{ hz, db }], loudness: { momentary_lufs, short_term_lufs, \
    integrated_lufs, true_peak_db, history: [[t, momentary, short_term]] } }";

/// The session-analysis agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.audio_debug_get",
                tool: "audio_debug_get",
                description: "Audio session analysis (mixer dock → Session analysis): the voice start/stop \
                    event log with session times, the live voices with their filter match and debug mute, \
                    the voices alive at the scrub cursor (or `at`), the final mix's peak/RMS and band \
                    spectrum, and the loudness history. Reads the play world while playing.",
                params: GET_PARAMS,
                result: STATE,
                mutating: false,
                permission: Permission::Read,
            },
            debug_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.audio_debug_set",
                tool: "audio_debug_set",
                description: "Drive audio session analysis: start or stop capture, set the voice filter and \
                    what it does (mute matches or solo matches, through a debug mute that never changes \
                    authored volumes), scrub the timeline cursor or clear the session. Not an undo step: \
                    it changes what the session hears, not the document.",
                params: SET_PARAMS,
                result: STATE,
                mutating: true,
                permission: Permission::Play,
            },
            debug_set as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
