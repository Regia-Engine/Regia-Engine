// SPDX-License-Identifier: MPL-2.0
//! The voice-chat section of the audio mixer dock (`book/agents/voice-chat.md`, spec 59 § 6,
//! ADR-16837): the transmit state and talk gate, the noise suppressor that runs, and one row per
//! remote speaker with its level, jitter, loss and a mute switch. Everything else is read-only.
//!
//! It shows the play world's session during play, otherwise the edit world's, when that world has
//! one. The UI and `editor.voice_panel_mute` only queue a mute in [`VoiceChatPanel`]; [`pump`]
//! (called from the mixer dock's pump every editor frame) applies the queue and reads the session,
//! so a section drawn twice in one egui frame never applies anything twice. A mute is the
//! listener's own and lives in the session, not in the document, so it is not an undo step.

use std::collections::BTreeMap;
use std::sync::PoisonError;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_audio::voice_chat::{
    JitterStats, NoiseSuppression, VoiceChatOutput, VoiceChatResource, VoiceChatSession,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::data_panels::{PanelError, opt_bool};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/voice-chat.md";

/// The level at the empty end of a speaker's level bar, in dBFS.
const LEVEL_BAR_FLOOR_DB: f32 = -60.0;

/// Which world the section shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    /// The driven world has no voice chat session.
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

/// One remote speaker as the section shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerRow {
    /// Sender slot.
    pub sender: u16,
    /// Playout state (`silent`, `buffering`, `speaking` or `draining`).
    pub state: &'static str,
    /// The listener muted this speaker.
    pub muted: bool,
    /// Dropped for another reason: a blocked or muted account.
    pub blocked: bool,
    /// Level in dBFS.
    pub level_db: f32,
    /// Placed through the listener's HRTF now.
    pub hrtf: bool,
    /// Interarrival jitter estimate in milliseconds.
    pub jitter_ms: f32,
    /// Share of played frames whose own packet was not there in time, in percent.
    pub loss_pct: f32,
    /// Packets stored.
    pub received: u64,
    /// Packets that came after their frame had played.
    pub late: u64,
    /// Times the buffer ran dry while playing.
    pub underruns: u64,
}

/// The session as the section shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceReadout {
    /// Transmit state name.
    pub state: &'static str,
    /// Talk mode name.
    pub mode: &'static str,
    /// Microphone path name.
    pub microphone: &'static str,
    /// The voice detector hears speech.
    pub gate_open: bool,
    /// Level that opens the detector, in dBFS.
    pub gate_on_db: f32,
    /// Level that closes the detector, in dBFS.
    pub gate_off_db: f32,
    /// Noise suppression the settings ask for.
    pub suppression_requested: NoiseSuppression,
    /// Noise suppression that runs.
    pub suppression_active: NoiseSuppression,
    /// Delay the running noise suppression adds, in milliseconds.
    pub suppression_latency_ms: f32,
    /// A listener has HRTF on.
    pub hrtf: bool,
    /// The remote speakers by sender slot.
    pub speakers: Vec<SpeakerRow>,
}

/// The share of `stats`' played frames whose own packet was not there in time, in percent: filled
/// from a later packet, from a spare copy, by concealment or by silence.
#[must_use]
pub fn loss_pct(stats: &JitterStats) -> f32 {
    let missing = stats.recovered + stats.spare_filled + stats.concealed + stats.silenced;
    let total = stats.played + missing;
    if total == 0 {
        return 0.0;
    }
    (missing as f64 * 100.0 / total as f64) as f32
}

impl VoiceReadout {
    /// Reads `session`; `output` tells which speakers go through the listener's HRTF.
    fn of(session: &VoiceChatSession, output: Option<&VoiceChatOutput>) -> Self {
        let status = session.status();
        let vad = session.talk_gate().vad();
        let chain = session.processing();
        let stats: BTreeMap<u16, JitterStats> = session
            .speaker_stats()
            .into_iter()
            .map(|(sender, s)| (sender, s.jitter))
            .collect();
        Self {
            state: status.state,
            mode: status.mode,
            microphone: status.microphone,
            gate_open: vad.is_active(),
            gate_on_db: vad.on_threshold_db(),
            gate_off_db: vad.off_threshold_db(),
            suppression_requested: chain.settings().noise_suppression,
            suppression_active: chain.active_noise_suppression(),
            suppression_latency_ms: chain.noise_suppression_latency_ms(),
            hrtf: output.is_some_and(VoiceChatOutput::hrtf),
            speakers: status
                .speakers
                .iter()
                .map(|s| {
                    let jitter = stats.get(&s.sender).copied().unwrap_or_default();
                    SpeakerRow {
                        sender: s.sender,
                        state: s.state,
                        muted: s.muted,
                        blocked: s.blocked && !s.muted,
                        level_db: s.level_db,
                        hrtf: output.is_some_and(|o| o.is_binaural(s.sender)),
                        jitter_ms: jitter.jitter_ms,
                        loss_pct: loss_pct(&jitter),
                        received: jitter.received,
                        late: jitter.late,
                        underruns: jitter.underruns,
                    }
                })
                .collect(),
        }
    }
}

/// The section's state (an editor resource): the last readout and the mutes waiting for the pump.
#[derive(Resource, Debug, Default)]
pub struct VoiceChatPanel {
    source: Source,
    readout: Option<VoiceReadout>,
    pending: BTreeMap<u16, bool>,
}

impl VoiceChatPanel {
    /// The world the last pump read.
    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    /// The session of the last pump (`None`: the driven world has no voice chat).
    #[must_use]
    pub fn readout(&self) -> Option<&VoiceReadout> {
        self.readout.as_ref()
    }

    /// Queues a mute or unmute of `sender` for the next pump.
    ///
    /// # Errors
    /// `voice_panel_no_session` when no session is shown, `voice_panel_speaker_not_found` when the
    /// session has no such speaker.
    pub fn request_mute(&mut self, sender: u16, muted: bool) -> Result<(), PanelError> {
        let Some(readout) = &self.readout else {
            return Err(PanelError::new(
                "voice_panel_no_session",
                "no voice chat session: add regia_audio::voice_chat::VoiceChatPlugin and play",
            ));
        };
        if !readout.speakers.iter().any(|s| s.sender == sender) {
            return Err(PanelError::new(
                "voice_panel_speaker_not_found",
                format!("no remote speaker with sender slot {sender}"),
            ));
        }
        self.pending.insert(sender, muted);
        Ok(())
    }

    fn step(&mut self, world: &World, source: Source) {
        let Some(resource) = world.get_resource::<VoiceChatResource>() else {
            self.source = Source::None;
            self.readout = None;
            self.pending.clear();
            return;
        };
        if self.source != source {
            // Sender slots of another world's session name other people.
            self.pending.clear();
            self.source = source;
        }
        let mut session = resource.0.lock().unwrap_or_else(PoisonError::into_inner);
        for (sender, muted) in std::mem::take(&mut self.pending) {
            // The session queues the transport's mute hint itself.
            session.mute_sender(sender, muted);
        }
        self.readout = Some(VoiceReadout::of(
            &session,
            world.get_resource::<VoiceChatOutput>(),
        ));
    }
}

/// Each editor frame: applies the queued mutes to the play world's session during play (else the
/// edit world's) and reads it. Does nothing in a project without voice chat.
pub fn pump(edit: &mut World, play: Option<&mut World>) {
    let (driven, source): (&World, Source) = match &play {
        Some(world) => (world, Source::Play),
        None => (edit, Source::Edit),
    };
    if !driven.contains_resource::<VoiceChatResource>() && !edit.contains_resource::<VoiceChatPanel>() {
        return;
    }
    let _span = tracing::trace_span!(target: "regia_editor", "voice_panel_pump").entered();
    let mut panel = edit.remove_resource::<VoiceChatPanel>().unwrap_or_default();
    match play {
        Some(world) => panel.step(world, source),
        None => panel.step(edit, source),
    }
    edit.insert_resource(panel);
}

/// The voice-chat section, drawn inside the mixer dock.
pub fn voice_section(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world.get_resource_or_insert_with(VoiceChatPanel::default);
    egui::CollapsingHeader::new(tr!("ed-voice-chat-panel-title", "Voice chat"))
        .id_salt("voice-chat-section")
        .show(ui, |ui| section_body(ui, &mut panel));
}

fn section_body(ui: &mut egui::Ui, panel: &mut VoiceChatPanel) {
    let Some(readout) = panel.readout.as_ref() else {
        ui.weak(tr!(
            "ed-voice-chat-panel-none",
            "No voice chat in this world (add regia_audio::voice_chat::VoiceChatPlugin and play)."
        ));
        return;
    };
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!(
            "ed-voice-chat-panel-transmit",
            "Transmit: { $state } ({ $mode }), microphone: { $microphone }",
            state = readout.state,
            mode = readout.mode,
            microphone = readout.microphone
        ));
    });
    ui.horizontal_wrapped(|ui| {
        let (text, color) = if readout.gate_open {
            (
                tr!("ed-voice-chat-panel-gate-open", "Gate: speech"),
                tokens.accents.ok,
            )
        } else {
            (
                tr!("ed-voice-chat-panel-gate-closed", "Gate: closed"),
                tokens.muted,
            )
        };
        ui.colored_label(color, text);
        ui.label(
            egui::RichText::new(tr!(
                "ed-voice-chat-panel-gate-levels",
                "opens at { $on } dB, closes at { $off } dB",
                on = format!("{:.0}", readout.gate_on_db),
                off = format!("{:.0}", readout.gate_off_db)
            ))
            .small()
            .monospace(),
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!(
            "ed-voice-chat-panel-suppression",
            "Noise suppression: { $active }, { $latency } ms",
            active = suppression_name(readout.suppression_active),
            latency = format!("{:.0}", readout.suppression_latency_ms)
        ));
        if readout.suppression_active != readout.suppression_requested {
            ui.colored_label(
                tokens.warn,
                tr!(
                    "ed-voice-chat-panel-suppression-fallback",
                    "{ $requested } is not in this build",
                    requested = suppression_name(readout.suppression_requested)
                ),
            );
        }
    });
    if readout.speakers.is_empty() {
        ui.weak(tr!("ed-voice-chat-panel-no-speakers", "No remote speakers."));
        return;
    }
    let mut request = None;
    egui::ScrollArea::horizontal()
        .id_salt("voice-chat-speakers-scroll")
        .show(ui, |ui| {
            egui::Grid::new("voice-chat-speakers")
                .striped(true)
                .num_columns(7)
                .show(ui, |ui| {
                    for title in [
                        tr!("ed-voice-chat-panel-col-speaker", "Speaker"),
                        tr!("ed-voice-chat-panel-col-state", "State"),
                        tr!("ed-voice-chat-panel-col-level", "Level"),
                        tr!("ed-voice-chat-panel-col-jitter", "Jitter"),
                        tr!("ed-voice-chat-panel-col-loss", "Loss"),
                        tr!("ed-voice-chat-panel-col-placement", "Placement"),
                        tr!("ed-voice-chat-panel-col-mute", "Mute"),
                    ] {
                        ui.label(egui::RichText::new(title).small().strong());
                    }
                    ui.end_row();
                    for row in &readout.speakers {
                        if let Some(muted) = speaker_row(ui, row, &tokens) {
                            request = Some((row.sender, muted));
                        }
                        ui.end_row();
                    }
                });
        });
    if let Some((sender, muted)) = request {
        panel.pending.insert(sender, muted);
    }
}

/// Draws one speaker's cells; returns the new mute state when the listener switched it.
fn speaker_row(ui: &mut egui::Ui, row: &SpeakerRow, tokens: &crate::theme::ThemeTokens) -> Option<bool> {
    let mono = |text: String| egui::RichText::new(text).small().monospace();
    ui.label(mono(row.sender.to_string()));
    if row.blocked {
        ui.colored_label(tokens.warn, tr!("ed-voice-chat-panel-blocked", "blocked"));
    } else {
        ui.label(mono(row.state.to_owned()));
    }
    let level = if row.level_db.is_finite() {
        row.level_db
    } else {
        f32::MIN
    };
    let filled = ((level - LEVEL_BAR_FLOOR_DB) / -LEVEL_BAR_FLOOR_DB).clamp(0.0, 1.0);
    ui.add(
        egui::ProgressBar::new(filled)
            .desired_width(96.0)
            .text(mono(format!("{:.0} dB", level.max(-120.0)))),
    );
    ui.label(mono(format!("{:.1} ms", row.jitter_ms)));
    ui.label(mono(format!("{:.1} %", row.loss_pct)))
        .on_hover_text(tr!(
            "ed-voice-chat-panel-loss-tip",
            "{ $received } packets received, { $late } late, { $underruns } underruns",
            received = row.received,
            late = row.late,
            underruns = row.underruns
        ));
    ui.label(mono(
        if row.hrtf {
            tr!("ed-voice-chat-panel-placement-hrtf", "HRTF")
        } else {
            tr!("ed-voice-chat-panel-placement-stereo", "stereo")
        }
        .to_string(),
    ));
    let mut muted = row.muted;
    let name = tr!(
        "ed-voice-chat-panel-mute-speaker",
        "Mute speaker { $sender }",
        sender = row.sender
    );
    let response = crate::a11y_audit::bare_checkbox(ui, &mut muted, &name);
    response.changed().then_some(muted)
}

// ---- agent surface ----

/// The error codes of `editor.voice_panel_*`.
pub const ERROR_CODES: &[&str] = &[
    "voice_panel_bad_value",
    "voice_panel_no_session",
    "voice_panel_speaker_not_found",
];

fn suppression_name(level: NoiseSuppression) -> &'static str {
    match level {
        NoiseSuppression::Off => "off",
        NoiseSuppression::Light => "light",
        NoiseSuppression::Strong => "strong",
    }
}

/// The `editor.voice_panel_get` result for `panel`.
#[must_use]
pub fn state_json(panel: &VoiceChatPanel) -> Value {
    json!({
        "source": panel.source.name(),
        "session": panel.readout.as_ref().map(|r| json!({
            "state": r.state,
            "mode": r.mode,
            "microphone": r.microphone,
            "gate": { "open": r.gate_open, "on_db": r.gate_on_db, "off_db": r.gate_off_db },
            "noise_suppression": {
                "requested": suppression_name(r.suppression_requested),
                "active": suppression_name(r.suppression_active),
                "latency_ms": r.suppression_latency_ms,
            },
            "hrtf": r.hrtf,
            "speakers": r.speakers.iter().map(|s| json!({
                "sender": s.sender,
                "state": s.state,
                "muted": s.muted,
                "blocked": s.blocked,
                "level_db": s.level_db.is_finite().then_some(s.level_db),
                "hrtf": s.hrtf,
                "jitter_ms": s.jitter_ms,
                "loss_pct": s.loss_pct,
                "received": s.received,
                "late": s.late,
                "underruns": s.underruns,
            })).collect::<Vec<_>>(),
        })),
        "pending_mutes": panel.pending.iter()
            .map(|(sender, muted)| json!({ "sender": sender, "muted": muted }))
            .collect::<Vec<_>>(),
    })
}

fn playing(world: &World) -> bool {
    world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|s| s.mode.is_some())
}

/// Outside play the edit world is read now, so the answer is fresh.
fn pump_edit(world: &mut World) {
    world.get_resource_or_insert_with(VoiceChatPanel::default);
    if !playing(world) {
        pump(world, None);
    }
}

fn panel_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    pump_edit(world);
    Ok(state_json(world.resource::<VoiceChatPanel>()))
}

fn panel_mute(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad = |message: &str| PanelError::new("voice_panel_bad_value", message).rpc(HINT);
    let sender = params
        .get("sender")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .ok_or_else(|| bad("`sender` must be a sender slot, 0 to 65535"))?;
    let muted = opt_bool(params, "muted")?.ok_or_else(|| bad("`muted` is required"))?;
    pump_edit(world);
    world
        .resource_mut::<VoiceChatPanel>()
        .request_mute(sender, muted)
        .map_err(|e| e.rpc(HINT))?;
    pump_edit(world);
    Ok(state_json(world.resource::<VoiceChatPanel>()))
}

const MUTE_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "sender",
        kind: "integer",
        required: true,
        description: "The speaker's sender slot, as listed by editor.voice_panel_get.",
    },
    ParamSchema {
        name: "muted",
        kind: "boolean",
        required: true,
        description: "true mutes the speaker for this listener, false lifts the mute.",
    },
];

const STATE: &str = "{ source, session: { state, mode, microphone, gate: { open, on_db, off_db }, \
    noise_suppression: { requested, active, latency_ms }, hrtf, speakers: [{ sender, state, muted, blocked, \
    level_db, hrtf, jitter_ms, loss_pct, received, late, underruns }] } | null, \
    pending_mutes: [{ sender, muted }] }";

/// The voice-chat section's agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.voice_panel_get",
                tool: "voice_panel_get",
                description: "What the mixer dock's Voice chat section shows: transmit state, talk gate and \
                    its thresholds, the noise suppressor that runs, and per remote speaker the level, jitter, \
                    loss, HRTF placement and mute. Reads the play world's session while playing, as of the \
                    last editor frame; `session` is null in a world without voice chat.",
                params: &[],
                result: STATE,
                mutating: false,
                permission: Permission::Read,
            },
            panel_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.voice_panel_mute",
                tool: "voice_panel_mute",
                description: "Mute or unmute one remote speaker for this listener, as the Voice chat \
                    section's Mute switch does. While playing the change applies on the next editor frame \
                    and is listed in `pending_mutes` until then. It is not saved and is not an undo step.",
                params: MUTE_PARAMS,
                result: STATE,
                mutating: true,
                permission: Permission::Play,
            },
            panel_mute as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
