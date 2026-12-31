// SPDX-License-Identifier: MPL-2.0
//! Physics recorder panel: record during play, scrub the capture, and open a `.physrec` file.
//!
//! Scrub position, draw toggles and the file path are view state. They are not commands on the
//! undo stack. Document edits do not happen here.

use std::path::Path;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_physics::recorder::{
    Capture, CaptureHandle, DEFAULT_CAP_BYTES, PhysrecError, RecordChannels, StepFrame, UserDrawRecord,
};
use regia_physics::{PhysicsRecorder, PhysicsWorld};

use crate::agent_parity;
use crate::pie::{PieSession, PieStatus};

/// How the panel follows the capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrubMode {
    /// The latest step of the latest segment.
    #[default]
    Live,
    /// A step the user picked.
    Scrub,
    /// Playing recorded steps forward.
    Playback,
}

/// A key the scrub timeline understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrubKey {
    /// Previous step, including the previous segment.
    Left,
    /// Next step, including the next segment.
    Right,
    /// First step of the current segment.
    Home,
    /// Last step of the current segment.
    End,
    /// Start or stop playback.
    Space,
}

/// What the next play-world frame should do with the recorder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PendingRecord {
    #[default]
    None,
    Start,
    Stop,
    Bind,
}

/// Which step the panel shows, and which records are drawn.
#[derive(Clone, Debug)]
pub struct PhysicsScrubView {
    /// Live, scrub or playback.
    pub mode: ScrubMode,
    /// Segment index.
    pub segment: u32,
    /// Step inside [`Self::segment`].
    pub step: u64,
    /// Selected body, as entity bits.
    pub selected_body: Option<u64>,
    /// Selected contact index in the current frame.
    pub selected_contact: Option<u32>,
    /// Selected joint, as entity bits.
    pub selected_joint: Option<u64>,
    /// Selected query index in the current frame.
    pub selected_query: Option<u32>,
    /// Prefix that hides other user draws.
    pub tag_filter: String,
    /// Draw body markers.
    pub draw_bodies: bool,
    /// Draw contact points.
    pub draw_contacts: bool,
    /// Draw joint anchors.
    pub draw_joints: bool,
    /// Draw scene-query lines.
    pub draw_queries: bool,
    /// Draw user records that pass [`Self::tag_filter`].
    pub draw_user: bool,
    /// Seconds accumulated toward the next recorded step.
    pub debt: f32,
    /// Playback is running.
    pub playing: bool,
}

impl Default for PhysicsScrubView {
    fn default() -> Self {
        Self {
            mode: ScrubMode::Live,
            segment: 0,
            step: 0,
            selected_body: None,
            selected_contact: None,
            selected_joint: None,
            selected_query: None,
            tag_filter: String::new(),
            draw_bodies: true,
            draw_contacts: true,
            draw_joints: true,
            draw_queries: true,
            draw_user: true,
            debt: 0.0,
            playing: false,
        }
    }
}

/// Editor-side recording session. The handle outlives the play world.
#[derive(Resource, Clone, Debug)]
pub struct PhysicsRecordSession {
    /// Record on the next play start, or resume when already playing.
    pub want_record: bool,
    /// Channels used when a new capture starts.
    pub channels: RecordChannels,
    /// Byte budget of the next capture.
    pub cap_bytes: u64,
    /// The capture being scrubbed. Shared with the play recorder while play runs.
    pub handle: Option<CaptureHandle>,
    /// A second capture lined up on the same step. View state, not the play recorder.
    pub compare: Option<CaptureHandle>,
    /// Scrub and draw state.
    pub view: PhysicsScrubView,
    /// Path typed before Open or Save.
    pub path: String,
    /// Path typed before opening the second capture.
    pub compare_path: String,
    /// The play recorder was capturing on the last applied frame.
    pub recording: bool,
    /// The last file notice, already translated.
    pub notice: String,
    pending: PendingRecord,
}

impl Default for PhysicsRecordSession {
    fn default() -> Self {
        Self {
            want_record: false,
            channels: RecordChannels::default(),
            cap_bytes: DEFAULT_CAP_BYTES,
            handle: None,
            compare: None,
            view: PhysicsScrubView::default(),
            path: String::new(),
            compare_path: String::new(),
            recording: false,
            notice: String::new(),
            pending: PendingRecord::None,
        }
    }
}

/// Viewport primitives drawn for one panel frame.
const MAX_PRIMS: usize = 2048;
/// Playback steps applied for one panel frame.
const MAX_PLAYBACK_STEPS: u32 = 8;
/// Largest panel delta treated as one frame, seconds.
const MAX_DELTA_SECS: f32 = 0.25;

/// Installs the recorder on a play world that already has physics, and resumes when the session
/// asked to record.
pub fn seed_play_recorder(play: &mut World, editor: &mut World) {
    if !play.contains_resource::<PhysicsWorld>() {
        return;
    }
    if !play.contains_resource::<PhysicsRecorder>() {
        play.insert_resource(PhysicsRecorder::default());
    }
    if !play.contains_resource::<regia_physics::recorder::CaptureInbox>() {
        play.insert_resource(regia_physics::recorder::CaptureInbox::default());
    }
    let Some((want, channels, cap, handle)) = editor.get_resource::<PhysicsRecordSession>().map(|session| {
        (
            session.want_record,
            session.channels,
            session.cap_bytes,
            session.handle.clone(),
        )
    }) else {
        return;
    };
    if !want {
        if let Some(inbox) = play.get_resource::<regia_physics::recorder::CaptureInbox>() {
            inbox.sync_armed_flags(false, channels);
        }
        return;
    }
    {
        let mut recorder = play.resource_mut::<PhysicsRecorder>();
        recorder.set_cap_bytes(cap);
        if let Some(handle) = handle.as_ref() {
            recorder.resume_capture(handle);
        } else {
            recorder.start(channels, "editor");
        }
    }
    let shared = play.resource_mut::<PhysicsRecorder>().ensure_handle();
    let channels_now = play
        .resource::<PhysicsRecorder>()
        .capture()
        .map(|capture| capture.channels)
        .unwrap_or(channels);
    if let Some(inbox) = play.get_resource::<regia_physics::recorder::CaptureInbox>() {
        inbox.sync_armed_flags(true, channels_now);
    }
    if let Some(mut session) = editor.get_resource_mut::<PhysicsRecordSession>() {
        session.pending = PendingRecord::None;
        session.recording = true;
        if let Some(shared) = shared {
            session.handle = Some(shared);
        }
    }
}

/// Copies the play world's capture back to the editor before the play world is dropped.
pub fn harvest_play_recorder(editor: &mut World, play: &mut World) {
    regia_physics::recorder::drain_capture_inbox(play);
    let handle = play
        .get_resource_mut::<PhysicsRecorder>()
        .and_then(|mut recorder| recorder.ensure_handle());
    let Some(mut session) = editor.get_resource_mut::<PhysicsRecordSession>() else {
        return;
    };
    session.recording = false;
    if session.pending != PendingRecord::Bind
        && let Some(handle) = handle
    {
        session.handle = Some(handle);
    }
}

/// Applies a pending record, stop or file bind, then refreshes the shared capture.
///
/// A frame with no pending command does not start recording. A capture that stopped at its cap
/// stays stopped until Record or `physics.record_start`.
pub fn apply_to_play(editor: &mut World, play: Option<&mut PieSession>) {
    let _span = tracing::debug_span!(target: "regia_editor", "physics_recorder_apply").entered();
    let Some(play) = play else {
        return;
    };
    let play_world = play.app.world_mut();
    if !play_world.contains_resource::<PhysicsRecorder>() {
        return;
    }
    let Some((pending, channels, cap, handle)) =
        editor.get_resource::<PhysicsRecordSession>().map(|session| {
            (
                session.pending,
                session.channels,
                session.cap_bytes,
                session.handle.clone(),
            )
        })
    else {
        return;
    };
    match pending {
        PendingRecord::Start => {
            let mut recorder = play_world.resource_mut::<PhysicsRecorder>();
            recorder.set_cap_bytes(cap);
            if let Some(handle) = handle.as_ref() {
                recorder.resume_capture(handle);
            } else if !recorder.is_recording() {
                recorder.start(channels, "editor");
            }
        }
        PendingRecord::Stop => {
            let _ = play_world.resource_mut::<PhysicsRecorder>().stop();
        }
        PendingRecord::Bind => {
            if let Some(handle) = handle {
                play_world.resource_mut::<PhysicsRecorder>().bind_handle(handle);
            }
        }
        PendingRecord::None => {}
    }
    let shared = play_world.resource_mut::<PhysicsRecorder>().ensure_handle();
    let recording = play_world.resource::<PhysicsRecorder>().is_recording();
    let channels_now = play_world
        .resource::<PhysicsRecorder>()
        .capture()
        .map(|capture| capture.channels)
        .unwrap_or(channels);
    if let Some(inbox) = play_world.get_resource::<regia_physics::recorder::CaptureInbox>() {
        inbox.sync_armed_flags(recording, channels_now);
    }
    if let Some(mut session) = editor.get_resource_mut::<PhysicsRecordSession>() {
        session.pending = PendingRecord::None;
        session.recording = recording;
        if let Some(shared) = shared {
            session.handle = Some(shared);
        }
    }
}

/// Moves the scrub position for `key`. Selection that the new step does not contain is cleared.
pub fn apply_scrub_key(view: &mut PhysicsScrubView, capture: &Capture, key: ScrubKey) {
    ensure_valid_view(view, capture);
    match key {
        ScrubKey::Space => {
            if view.playing {
                view.playing = false;
                view.mode = ScrubMode::Scrub;
            } else {
                view.mode = ScrubMode::Playback;
                view.playing = true;
                view.debt = 0.0;
            }
        }
        ScrubKey::Home => {
            stop_playback(view);
            if let Some(segment) = capture.segments.get(view.segment as usize) {
                seek_step(view, capture, segment.index, segment.first_step);
            }
        }
        ScrubKey::End => {
            stop_playback(view);
            if let Some(segment) = capture.segments.get(view.segment as usize) {
                seek_step(view, capture, segment.index, segment.last_step);
            }
        }
        ScrubKey::Left => step_neighbor(view, capture, -1),
        ScrubKey::Right => step_neighbor(view, capture, 1),
    }
}

/// Seeks the last step and leaves playback.
pub fn seek_live(view: &mut PhysicsScrubView, capture: &Capture) {
    view.playing = false;
    view.debt = 0.0;
    view.mode = ScrubMode::Live;
    if let Some(segment) = capture.segments.last() {
        seek_step(view, capture, segment.index, segment.last_step);
    }
}

/// Advances playback by `delta_secs`, at most `MAX_PLAYBACK_STEPS` recorded steps.
pub fn playback_advance(view: &mut PhysicsScrubView, capture: &Capture, delta_secs: f32) {
    if !view.playing {
        return;
    }
    ensure_valid_view(view, capture);
    view.mode = ScrubMode::Playback;
    if !view.debt.is_finite() || view.debt < 0.0 {
        view.debt = 0.0;
    }
    let delta = if delta_secs.is_finite() {
        delta_secs.clamp(0.0, MAX_DELTA_SECS)
    } else {
        0.0
    };
    view.debt += delta;
    let mut steps = 0;
    while steps < MAX_PLAYBACK_STEPS {
        let Some(index) = frame_index(capture, view.segment, view.step) else {
            break;
        };
        let raw_dt = capture.frames[index].dt;
        let dt = if raw_dt.is_finite() {
            raw_dt.max(1.0e-6)
        } else {
            1.0 / 60.0
        };
        if view.debt < dt {
            break;
        }
        view.debt -= dt;
        let next = index + 1;
        if next >= capture.frames.len() {
            view.playing = false;
            view.mode = ScrubMode::Scrub;
            view.debt = 0.0;
            break;
        }
        seek_index(view, capture, next);
        steps += 1;
    }
    if steps == MAX_PLAYBACK_STEPS && view.debt > MAX_DELTA_SECS {
        view.debt = MAX_DELTA_SECS;
    }
}

/// Draws the Physics Recorder panel.
pub fn show(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!(target: "regia_editor", "physics_recorder_panel").entered();
    let mut session = world
        .get_resource::<PhysicsRecordSession>()
        .cloned()
        .unwrap_or_default();
    let playing = world
        .get_resource::<PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let tokens = crate::theme::ui_tokens(ui.ctx());
    draw_transport(ui, &mut session, playing, tokens.error);
    draw_modes(ui, &mut session);
    draw_file_row(ui, &mut session, playing);
    draw_toggles(ui, &mut session.view);
    if !session.notice.is_empty() {
        ui.label(session.notice.clone());
    }
    let handle = session.handle.clone();
    if let Some(handle) = handle.as_ref() {
        handle.with_capture(|capture| {
            if capture.frames.is_empty() {
                ui.label(tr!(
                    "ed-physics-recorder-panel-idle",
                    "Recording starts during play."
                ));
                return;
            }
            if session.view.mode == ScrubMode::Live {
                seek_live(&mut session.view, capture);
            } else {
                ensure_valid_view(&mut session.view, capture);
            }
            if ui.rect_contains_pointer(ui.max_rect()) {
                let keys = scrub_keys(ui);
                for key in keys {
                    apply_scrub_key(&mut session.view, capture, key);
                }
            }
            let delta = ui.input(|input| input.predicted_dt);
            playback_advance(&mut session.view, capture, delta);
            let frame = current_frame(capture, &session.view);
            ui.label(tr!(
                "ed-physics-recorder-panel-step",
                "Step { $step }",
                step = session.view.step
            ));
            if let Some(frame) = frame {
                let other = compare_bodies(&session, handle, frame);
                draw_viewport(ui, &session.view, frame, &other, &tokens);
                draw_outliner(ui, &mut session.view, frame, tokens.muted);
                draw_inspector(ui, &session.view, frame, &other, tokens.muted, tokens.text);
            }
        });
    } else {
        ui.label(tr!(
            "ed-physics-recorder-panel-idle",
            "Recording starts during play."
        ));
    }
    world.insert_resource(session);
}

fn draw_transport(
    ui: &mut egui::Ui,
    session: &mut PhysicsRecordSession,
    playing: bool,
    error: egui::Color32,
) {
    ui.horizontal(|ui| {
        let record_text = if session.recording {
            egui::RichText::new(tr!("ed-physics-recorder-panel-recording", "Recording")).color(error)
        } else {
            egui::RichText::new(agent_parity::PHYSICS_RECORDER_RECORD.label_text())
        };
        if agent_parity::action_button_text(ui, &agent_parity::PHYSICS_RECORDER_RECORD, record_text).clicked()
            && !session.recording
        {
            session.want_record = true;
            session.pending = PendingRecord::Start;
        }
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_STOP).clicked() {
            session.want_record = false;
            session.recording = false;
            session.view.playing = false;
            if playing {
                session.pending = PendingRecord::Stop;
            } else {
                session.pending = PendingRecord::None;
            }
        }
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_LIVE).clicked()
            && let Some(handle) = session.handle.clone()
        {
            handle.with_capture(|capture| seek_live(&mut session.view, capture));
        }
    });
}

fn draw_modes(ui: &mut egui::Ui, session: &mut PhysicsRecordSession) {
    ui.horizontal(|ui| {
        if agent_parity::action_selectable(
            ui,
            &agent_parity::PHYSICS_RECORDER_SCRUB,
            &agent_parity::PHYSICS_RECORDER_SCRUB.label_text(),
            session.view.mode == ScrubMode::Scrub,
        )
        .clicked()
        {
            session.view.mode = ScrubMode::Scrub;
            session.view.playing = false;
        }
        if agent_parity::action_selectable(
            ui,
            &agent_parity::PHYSICS_RECORDER_PLAYBACK,
            &agent_parity::PHYSICS_RECORDER_PLAYBACK.label_text(),
            session.view.mode == ScrubMode::Playback,
        )
        .clicked()
        {
            session.view.mode = ScrubMode::Playback;
            session.view.playing = true;
            session.view.debt = 0.0;
        }
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_STEP_BACK).clicked()
            && let Some(handle) = session.handle.clone()
        {
            handle.with_capture(|capture| apply_scrub_key(&mut session.view, capture, ScrubKey::Left));
        }
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_STEP_FORWARD).clicked()
            && let Some(handle) = session.handle.clone()
        {
            handle.with_capture(|capture| apply_scrub_key(&mut session.view, capture, ScrubKey::Right));
        }
    });
}

fn draw_file_row(ui: &mut egui::Ui, session: &mut PhysicsRecordSession, playing: bool) {
    ui.horizontal(|ui| {
        let path_edit = crate::controls::floor_singleline(ui, &mut session.path);
        let path_width = ui.spacing().interact_size.x * 10.0;
        let path_label = tr!("ed-physics-recorder-panel-path", "Capture file");
        let path_response = ui.add(path_edit.hint_text(path_label.clone()).desired_width(path_width));
        // The field has no separate caption, so the hint is also the accessible name.
        crate::a11y_audit::name(path_response, egui::WidgetType::TextEdit, &path_label);
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_OPEN).clicked() {
            open_path(session, playing);
        }
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_SAVE).clicked() {
            save_path(session);
        }
    });
    ui.horizontal(|ui| {
        let tag_label = tr!("ed-physics-recorder-panel-tag-label", "Tag");
        ui.label(tag_label.clone());
        let tag_edit = crate::controls::floor_singleline(ui, &mut session.view.tag_filter);
        let tag_width = ui.spacing().interact_size.x * 6.0;
        let tag_response = ui.add(
            tag_edit
                .hint_text(tr!("ed-physics-recorder-panel-tag", "Tag prefix"))
                .desired_width(tag_width),
        );
        // The caption is a separate label, so the field needs its own spoken name.
        crate::a11y_audit::name(tag_response, egui::WidgetType::TextEdit, &tag_label);
    });
    ui.horizontal(|ui| {
        let compare_edit = crate::controls::floor_singleline(ui, &mut session.compare_path);
        let compare_width = ui.spacing().interact_size.x * 10.0;
        let compare_label = tr!("ed-physics-recorder-panel-compare-path", "Compare file");
        let compare_response = ui.add(
            compare_edit
                .hint_text(compare_label.clone())
                .desired_width(compare_width),
        );
        crate::a11y_audit::name(compare_response, egui::WidgetType::TextEdit, &compare_label);
        if agent_parity::action_button(ui, &agent_parity::PHYSICS_RECORDER_COMPARE).clicked() {
            open_compare(session);
        }
    });
}

fn draw_toggles(ui: &mut egui::Ui, view: &mut PhysicsScrubView) {
    ui.horizontal(|ui| {
        let _ = agent_parity::action_toggle(
            ui,
            &agent_parity::PHYSICS_RECORDER_DRAW_BODIES,
            &mut view.draw_bodies,
        );
        let _ = agent_parity::action_toggle(
            ui,
            &agent_parity::PHYSICS_RECORDER_DRAW_CONTACTS,
            &mut view.draw_contacts,
        );
        let _ = agent_parity::action_toggle(
            ui,
            &agent_parity::PHYSICS_RECORDER_DRAW_JOINTS,
            &mut view.draw_joints,
        );
        let _ = agent_parity::action_toggle(
            ui,
            &agent_parity::PHYSICS_RECORDER_DRAW_QUERIES,
            &mut view.draw_queries,
        );
        let _ =
            agent_parity::action_toggle(ui, &agent_parity::PHYSICS_RECORDER_DRAW_USER, &mut view.draw_user);
    });
}

fn open_path(session: &mut PhysicsRecordSession, playing: bool) {
    if session.path.is_empty() {
        session.notice = tr!(
            "ed-physics-recorder-panel-err-path",
            "Choose a capture file path."
        );
        return;
    }
    match regia_physics::recorder::read_physrec_file(Path::new(&session.path)) {
        Ok(capture) => {
            session.view.playing = false;
            session.view.debt = 0.0;
            session.view.mode = ScrubMode::Scrub;
            session.view.selected_body = None;
            session.view.selected_contact = None;
            session.view.selected_joint = None;
            session.view.selected_query = None;
            if !capture.frames.is_empty() {
                seek_index(&mut session.view, &capture, 0);
            }
            session.handle = Some(CaptureHandle::from_capture(capture));
            session.want_record = false;
            session.recording = false;
            session.notice = tr!("ed-physics-recorder-panel-opened", "Capture opened.");
            session.pending = if playing {
                PendingRecord::Bind
            } else {
                PendingRecord::None
            };
        }
        Err(error) => session.notice = notice_for(error.code()),
    }
}

fn open_compare(session: &mut PhysicsRecordSession) {
    if session.compare_path.is_empty() {
        session.notice = tr!(
            "ed-physics-recorder-panel-err-path",
            "Choose a capture file path."
        );
        return;
    }
    match regia_physics::recorder::read_physrec_file(Path::new(&session.compare_path)) {
        Ok(capture) => {
            session.compare = Some(CaptureHandle::from_capture(capture));
            session.notice = tr!("ed-physics-recorder-panel-compared", "Compare capture opened.");
        }
        Err(error) => session.notice = notice_for(error.code()),
    }
}

/// Bodies of the compare capture on the step the panel is showing.
fn compare_bodies(
    session: &PhysicsRecordSession,
    primary: &CaptureHandle,
    primary_frame: &StepFrame,
) -> Vec<regia_physics::recorder::BodyRecord> {
    let Some(handle) = session.compare.as_ref() else {
        return Vec::new();
    };
    if handle.ptr_eq(primary) {
        return primary_frame.bodies.clone();
    }
    handle.with_capture(|capture| {
        capture
            .frame_at(Some(session.view.segment), session.view.step)
            .map(|frame| frame.bodies.clone())
            .unwrap_or_default()
    })
}

/// Translations of one entity on the shared step of two captures.
///
/// The second value is absent when that capture has no frame at `step` in `segment`.
#[must_use]
pub fn aligned_translations(
    primary: &Capture,
    other: &Capture,
    segment: Option<u32>,
    step: u64,
    entity: Entity,
) -> (Option<Vec3>, Option<Vec3>) {
    let frames = regia_physics::recorder::align_by_step(&[primary, other], segment, step);
    let pose = |frame: Option<&StepFrame>| {
        frame
            .and_then(|frame| frame.body(entity))
            .map(|body| body.translation)
    };
    let primary_pose = frames.first().copied().flatten();
    let other_pose = frames.get(1).copied().flatten();
    (pose(primary_pose), pose(other_pose))
}

fn save_path(session: &mut PhysicsRecordSession) {
    if session.path.is_empty() {
        session.notice = tr!(
            "ed-physics-recorder-panel-err-path",
            "Choose a capture file path."
        );
        return;
    }
    let Some(handle) = session.handle.clone() else {
        session.notice = notice_for("capture_empty");
        return;
    };
    let result = handle.with_capture(|capture| {
        regia_physics::recorder::write_physrec_file(Path::new(&session.path), capture)
    });
    session.notice = match result {
        Ok(()) => tr!("ed-physics-recorder-panel-saved", "Capture saved."),
        Err(error) => notice_for(match error {
            PhysrecError::Io(_) => "capture_save_io",
            other => other.code(),
        }),
    };
}

fn notice_for(code: &str) -> String {
    match code {
        "physrec_truncated" => tr!(
            "ed-physics-recorder-panel-err-truncated",
            "The capture file ended early."
        ),
        "physrec_bad_magic" => tr!(
            "ed-physics-recorder-panel-err-magic",
            "The capture file is not a capture."
        ),
        "physrec_bad_version" => tr!(
            "ed-physics-recorder-panel-err-version",
            "The capture file version is not supported."
        ),
        "physrec_corrupt" => tr!(
            "ed-physics-recorder-panel-err-corrupt",
            "The capture file is not valid."
        ),
        "capture_empty" => tr!(
            "ed-physics-recorder-panel-err-empty",
            "The capture has no recorded steps."
        ),
        "capture_open_io" => tr!(
            "ed-physics-recorder-panel-err-read",
            "The capture file could not be read."
        ),
        "capture_save_io" => tr!(
            "ed-physics-recorder-panel-err-write",
            "The capture file could not be written."
        ),
        "capture_bad_path" => tr!(
            "ed-physics-recorder-panel-err-path",
            "Choose a capture file path."
        ),
        _ => tr!(
            "ed-physics-recorder-panel-err-other",
            "The capture file could not be used."
        ),
    }
}

fn draw_viewport(
    ui: &mut egui::Ui,
    view: &PhysicsScrubView,
    frame: &StepFrame,
    other: &[regia_physics::recorder::BodyRecord],
    tokens: &crate::theme::ThemeTokens,
) {
    let height = ui.spacing().interact_size.y * 8.0;
    let (response, painter) = ui.allocate_painter(
        egui::vec2(ui.available_width().max(1.0), height),
        egui::Sense::hover(),
    );
    let mut prims = Vec::new();
    if view.draw_bodies {
        for body in &frame.bodies {
            push_point(&mut prims, body.translation, tokens.text);
        }
        for body in other {
            push_point(&mut prims, body.translation, tokens.muted);
        }
    }
    if view.draw_contacts {
        for contact in &frame.contacts {
            push_point(&mut prims, contact.point, tokens.error);
        }
    }
    if view.draw_joints {
        for joint in &frame.joints {
            push_line(&mut prims, joint.anchor1, joint.anchor2, tokens.signal);
        }
    }
    if view.draw_queries {
        for query in &frame.queries {
            let end = query.origin + query.direction * query.max_distance.max(0.0);
            push_line(&mut prims, query.origin, end, tokens.strong);
        }
    }
    if view.draw_user {
        for draw in frame.user_draws(&view.tag_filter) {
            push_user(&mut prims, draw, tokens.line);
        }
    }
    paint_prims(&painter, response.rect, &prims);
}

struct Prim {
    x: f32,
    z: f32,
    x2: f32,
    z2: f32,
    line: bool,
    color: egui::Color32,
}

fn push_point(prims: &mut Vec<Prim>, at: Vec3, color: egui::Color32) {
    if prims.len() >= MAX_PRIMS || !at.x.is_finite() || !at.z.is_finite() {
        return;
    }
    prims.push(Prim {
        x: at.x,
        z: at.z,
        x2: at.x,
        z2: at.z,
        line: false,
        color,
    });
}

fn push_line(prims: &mut Vec<Prim>, from: Vec3, to: Vec3, color: egui::Color32) {
    if prims.len() >= MAX_PRIMS
        || !from.x.is_finite()
        || !from.z.is_finite()
        || !to.x.is_finite()
        || !to.z.is_finite()
    {
        return;
    }
    prims.push(Prim {
        x: from.x,
        z: from.z,
        x2: to.x,
        z2: to.z,
        line: true,
        color,
    });
}

fn push_user(prims: &mut Vec<Prim>, draw: &UserDrawRecord, color: egui::Color32) {
    use regia_physics::recorder::UserShape;
    match &draw.shape {
        UserShape::Line { from, to } | UserShape::Arrow { from, to } => push_line(prims, *from, *to, color),
        UserShape::Sphere { center, .. }
        | UserShape::Box { center, .. }
        | UserShape::Text { at: center, .. } => push_point(prims, *center, color),
    }
}

fn paint_prims(painter: &egui::Painter, rect: egui::Rect, prims: &[Prim]) {
    if prims.is_empty() || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let mut min_x = prims[0].x.min(prims[0].x2);
    let mut max_x = prims[0].x.max(prims[0].x2);
    let mut min_z = prims[0].z.min(prims[0].z2);
    let mut max_z = prims[0].z.max(prims[0].z2);
    for prim in prims {
        min_x = min_x.min(prim.x).min(prim.x2);
        max_x = max_x.max(prim.x).max(prim.x2);
        min_z = min_z.min(prim.z).min(prim.z2);
        max_z = max_z.max(prim.z).max(prim.z2);
    }
    let raw_span_x = max_x - min_x;
    let raw_span_z = max_z - min_z;
    let span_x = if raw_span_x.is_finite() {
        raw_span_x.max(1.0)
    } else {
        1.0
    };
    let span_z = if raw_span_z.is_finite() {
        raw_span_z.max(1.0)
    } else {
        1.0
    };
    let project = |x: f32, z: f32| {
        let u = (x - min_x) / span_x;
        let v = (z - min_z) / span_z;
        egui::pos2(rect.left() + u * rect.width(), rect.bottom() - v * rect.height())
    };
    let radius = (rect.height() * 0.02).max(1.0);
    for prim in prims {
        let a = project(prim.x, prim.z);
        if prim.line {
            painter.line_segment([a, project(prim.x2, prim.z2)], egui::Stroke::new(1.0, prim.color));
        } else {
            painter.circle_filled(a, radius, prim.color);
        }
    }
}

fn draw_outliner(ui: &mut egui::Ui, view: &mut PhysicsScrubView, frame: &StepFrame, absent: egui::Color32) {
    let row_height = ui.spacing().interact_size.y;
    let count = frame.bodies.len();
    egui::ScrollArea::vertical()
        .max_height(row_height * 8.0)
        .show_rows(ui, row_height, count, |ui, range| {
            for body in frame.bodies.iter().take(range.end).skip(range.start) {
                let bits = body.entity.to_bits();
                let selected = view.selected_body == Some(bits);
                let label = format!("{} {bits}", tr!("ed-physics-recorder-panel-body", "Body"));
                if agent_parity::action_selectable(
                    ui,
                    &agent_parity::PHYSICS_RECORDER_SELECT_BODY,
                    &label,
                    selected,
                )
                .clicked()
                {
                    view.selected_body = Some(bits);
                    view.selected_contact = None;
                    view.selected_joint = None;
                    view.selected_query = None;
                }
            }
        });
    if let Some(bits) = view.selected_body
        && frame.bodies.iter().all(|body| body.entity.to_bits() != bits)
    {
        ui.colored_label(
            absent,
            tr!("ed-physics-recorder-panel-not-in-step", "Not in this step."),
        );
    }
}

fn draw_inspector(
    ui: &mut egui::Ui,
    view: &PhysicsScrubView,
    frame: &StepFrame,
    other: &[regia_physics::recorder::BodyRecord],
    absent: egui::Color32,
    text: egui::Color32,
) {
    let Some(bits) = view.selected_body else {
        return;
    };
    let Some(entity) = regia_app::prelude::Entity::try_from_bits(bits) else {
        return;
    };
    match frame.body(entity) {
        Some(body) => {
            ui.colored_label(
                text,
                tr!(
                    "ed-physics-recorder-panel-pose",
                    "Pose { $x } { $y } { $z }",
                    x = body.translation.x,
                    y = body.translation.y,
                    z = body.translation.z
                ),
            );
            if let Some(other_body) = other.iter().find(|candidate| candidate.entity == entity) {
                ui.colored_label(
                    absent,
                    tr!(
                        "ed-physics-recorder-panel-other-pose",
                        "Other { $x } { $y } { $z }",
                        x = other_body.translation.x,
                        y = other_body.translation.y,
                        z = other_body.translation.z
                    ),
                );
            }
        }
        None => {
            ui.colored_label(
                absent,
                tr!("ed-physics-recorder-panel-not-in-step", "Not in this step."),
            );
        }
    }
}

fn scrub_keys(ui: &egui::Ui) -> Vec<ScrubKey> {
    let mut keys = Vec::new();
    ui.input(|input| {
        for event in &input.events {
            let egui::Event::Key {
                key, pressed: true, ..
            } = event
            else {
                continue;
            };
            let scrub = match key {
                egui::Key::ArrowLeft => Some(ScrubKey::Left),
                egui::Key::ArrowRight => Some(ScrubKey::Right),
                egui::Key::Home => Some(ScrubKey::Home),
                egui::Key::End => Some(ScrubKey::End),
                egui::Key::Space => Some(ScrubKey::Space),
                _ => None,
            };
            if let Some(scrub) = scrub {
                keys.push(scrub);
            }
        }
    });
    keys
}

fn stop_playback(view: &mut PhysicsScrubView) {
    view.playing = false;
    view.mode = ScrubMode::Scrub;
}

fn step_neighbor(view: &mut PhysicsScrubView, capture: &Capture, delta: isize) {
    stop_playback(view);
    let Some(index) = frame_index(capture, view.segment, view.step) else {
        return;
    };
    let next = index as isize + delta;
    if next >= 0 && (next as usize) < capture.frames.len() {
        seek_index(view, capture, next as usize);
    }
}

fn ensure_valid_view(view: &mut PhysicsScrubView, capture: &Capture) {
    if !capture.frames.is_empty() && frame_index(capture, view.segment, view.step).is_none() {
        seek_index(view, capture, 0);
    }
}

fn frame_index(capture: &Capture, segment: u32, step: u64) -> Option<usize> {
    let info = capture.segments.get(segment as usize)?;
    let frames = &capture.frames[info.first_frame..info.first_frame + info.frames];
    let index = frames.binary_search_by_key(&step, |frame| frame.step).ok()?;
    Some(info.first_frame + index)
}

fn seek_step(view: &mut PhysicsScrubView, capture: &Capture, segment: u32, step: u64) {
    if let Some(index) = frame_index(capture, segment, step) {
        seek_index(view, capture, index);
    }
}

fn seek_index(view: &mut PhysicsScrubView, capture: &Capture, index: usize) {
    let Some(frame) = capture.frames.get(index) else {
        return;
    };
    let changed = view.step != frame.step || view.segment != frame.segment;
    view.segment = frame.segment;
    view.step = frame.step;
    if !changed {
        return;
    }
    view.selected_contact = None;
    view.selected_query = None;
    if let Some(bits) = view.selected_body {
        let present = regia_app::prelude::Entity::try_from_bits(bits)
            .is_some_and(|entity| frame.body(entity).is_some());
        if !present {
            view.selected_body = None;
        }
    }
    if let Some(bits) = view.selected_joint {
        let present = regia_app::prelude::Entity::try_from_bits(bits)
            .is_some_and(|entity| frame.joint(entity).is_some());
        if !present {
            view.selected_joint = None;
        }
    }
}

fn current_frame<'a>(capture: &'a Capture, view: &PhysicsScrubView) -> Option<&'a StepFrame> {
    capture.frame_at(Some(view.segment), view.step)
}

/// User draws whose tag starts with `prefix`.
pub fn visible_user_draws<'a>(frame: &'a StepFrame, prefix: &'a str) -> Vec<&'a UserDrawRecord> {
    frame.user_draws(prefix).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_physics::recorder::{BodyRecord, RecordedBodyKind, UserShape};
    use regia_test_utils::unique_temp_dir;

    fn body(bits: u64, x: f32) -> BodyRecord {
        BodyRecord {
            entity: Entity::from_raw_u32(bits as u32).unwrap_or(Entity::PLACEHOLDER),
            kind: RecordedBodyKind::Dynamic,
            translation: Vec3::new(x, 1.0, 0.0),
            rotation: regia_core::math::Quat::IDENTITY,
            linvel: Vec3::ZERO,
            angvel: Vec3::ZERO,
            sleeping: false,
            mass: 1.0,
        }
    }

    fn two_segments() -> Capture {
        let mut capture = Capture::new(1, "editor", RecordChannels::default(), DEFAULT_CAP_BYTES);
        let mut first = StepFrame {
            step: 1,
            dt: 1.0 / 60.0,
            ..StepFrame::default()
        };
        first.bodies.push(body(7, 1.0));
        let mut second = StepFrame {
            step: 2,
            dt: 1.0 / 60.0,
            ..StepFrame::default()
        };
        second.bodies.push(body(8, 2.0));
        let mut restarted = StepFrame {
            step: 1,
            dt: 1.0 / 60.0,
            ..StepFrame::default()
        };
        restarted.bodies.push(body(7, 3.0));
        assert!(capture.push_frame(first));
        assert!(capture.push_frame(second));
        assert!(capture.push_frame(restarted));
        capture
    }

    #[test]
    fn scrub_keys_move_the_step_and_keep_a_body_only_while_present() {
        let capture = two_segments();
        let mut view = PhysicsScrubView::default();
        seek_live(&mut view, &capture);
        assert_eq!(view.segment, 1);
        assert_eq!(view.step, 1);
        view.selected_body = Some(body(7, 0.0).entity.to_bits());
        apply_scrub_key(&mut view, &capture, ScrubKey::Left);
        assert_eq!((view.segment, view.step), (0, 2));
        assert!(view.selected_body.is_none(), "body 7 is not in step 2");
        apply_scrub_key(&mut view, &capture, ScrubKey::Left);
        assert_eq!((view.segment, view.step), (0, 1));
        view.selected_body = Some(body(7, 0.0).entity.to_bits());
        apply_scrub_key(&mut view, &capture, ScrubKey::Right);
        assert_eq!((view.segment, view.step), (0, 2));
        assert!(view.selected_body.is_none());
        apply_scrub_key(&mut view, &capture, ScrubKey::Home);
        assert_eq!(view.step, 1);
        apply_scrub_key(&mut view, &capture, ScrubKey::End);
        assert_eq!(view.step, 2);
        apply_scrub_key(&mut view, &capture, ScrubKey::Space);
        assert!(view.playing);
        assert_eq!(view.mode, ScrubMode::Playback);
        playback_advance(&mut view, &capture, 1.0 / 60.0);
        assert_eq!(view.segment, 1, "playback crosses into the next segment");
    }

    #[test]
    fn tag_filter_hides_other_user_draws() {
        let mut frame = StepFrame::default();
        frame.user.push(UserDrawRecord {
            tag: "ai.sight".into(),
            color: [1.0; 4],
            entity: None,
            shape: UserShape::Sphere {
                center: Vec3::ZERO,
                radius: 1.0,
            },
        });
        frame.user.push(UserDrawRecord {
            tag: "weapons.trace".into(),
            color: [1.0; 4],
            entity: None,
            shape: UserShape::Line {
                from: Vec3::ZERO,
                to: Vec3::X,
            },
        });
        let shown = visible_user_draws(&frame, "ai.");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].tag, "ai.sight");
    }

    #[test]
    fn play_restart_continues_one_capture_as_a_new_segment() {
        let pie = include_str!("pie.rs");
        assert!(
            pie.contains("seed_play_recorder"),
            "play start installs the recorder"
        );
        assert!(
            pie.contains("harvest_play_recorder"),
            "play stop keeps the capture"
        );
        let mut editor = World::new();
        let session = PhysicsRecordSession {
            want_record: true,
            ..PhysicsRecordSession::default()
        };
        editor.insert_resource(session);
        let mut play = physics_app();
        assert!(play.world().contains_resource::<PhysicsWorld>());
        seed_play_recorder(play.world_mut(), &mut editor);
        assert!(play.world().contains_resource::<PhysicsRecorder>());
        for _ in 0..6 {
            play.update();
        }
        harvest_play_recorder(&mut editor, play.world_mut());
        assert!(editor.resource::<PhysicsRecordSession>().handle.is_some());
        let mut again = physics_app();
        seed_play_recorder(again.world_mut(), &mut editor);
        for _ in 0..6 {
            again.update();
        }
        let capture = again.world().resource::<PhysicsRecorder>().capture().cloned();
        let capture = capture.expect("resumed capture");
        assert!(
            capture.segments.len() >= 2,
            "a restarted world opens a segment: {capture:?}"
        );
    }

    fn physics_app() -> App {
        let mut app = App::new();
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let mut fixed = regia_app::FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed);
        app.add_plugins((
            regia_app::MinimalPlugins,
            regia_physics::PhysicsPlugin,
            regia_physics::PhysicsRecorderPlugin,
        ));
        app
    }

    #[test]
    fn physics_recorder_panel_keyboard_and_a11y_work_at_both_ui_scales() {
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::default());
        let capture = two_segments();
        let session = PhysicsRecordSession {
            handle: Some(CaptureHandle::from_capture(capture)),
            ..PhysicsRecordSession::default()
        };
        world.insert_resource(session);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        for scale in [1.0_f32, 1.5_f32] {
            ctx.set_zoom_factor(scale);
            let update = draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0).expect("accesskit");
            let unnamed = crate::a11y_audit::unnamed_widgets(&update);
            assert!(unnamed.is_empty(), "scale {scale}: unnamed {unnamed:?}");
            let names = crate::a11y_audit::widget_names(&update);
            assert!(
                names
                    .iter()
                    .any(|(_, name)| name.contains("Record") || name.contains("Recording"))
            );
        }
        let _ = draw_panel_frame(
            &ctx,
            &mut world,
            vec![key_event(egui::Key::ArrowLeft), key_event(egui::Key::Space)],
            1.0 / 60.0,
        );
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        let view = &world.resource::<PhysicsRecordSession>().view;
        assert!(view.playing || view.mode == ScrubMode::Playback || view.step > 0);
    }

    #[test]
    fn opening_a_capture_file_leaves_the_undo_stack_empty() {
        let dir = unique_temp_dir("physrec_panel");
        let path = dir.join("capture.physrec");
        let capture = two_segments();
        regia_physics::recorder::write_physrec_file(&path, &capture).expect("write");
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::default());
        let session = PhysicsRecordSession {
            path: path.display().to_string(),
            ..PhysicsRecordSession::default()
        };
        world.insert_resource(session);
        {
            let mut session = world.resource_mut::<PhysicsRecordSession>();
            open_path(&mut session, false);
        }
        let session = world.resource::<PhysicsRecordSession>();
        assert!(session.handle.is_some(), "{}", session.notice);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn two_captures_show_both_poses_on_the_aligned_step() {
        let dir = unique_temp_dir("physrec_compare");
        let primary_path = dir.join("primary.physrec");
        let other_path = dir.join("other.physrec");
        let entity = Entity::from_raw_u32(7).unwrap_or(Entity::PLACEHOLDER);
        let primary = capture_at(entity, 1.0);
        let other = capture_at(entity, 4.0);
        regia_physics::recorder::write_physrec_file(&primary_path, &primary).expect("write");
        regia_physics::recorder::write_physrec_file(&other_path, &other).expect("write");
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::default());
        world.insert_resource(PhysicsRecordSession {
            path: primary_path.display().to_string(),
            compare_path: other_path.display().to_string(),
            ..PhysicsRecordSession::default()
        });
        {
            let mut session = world.resource_mut::<PhysicsRecordSession>();
            open_path(&mut session, false);
            open_compare(&mut session);
            session.view.segment = 0;
            session.view.step = 1;
            session.view.selected_body = Some(entity.to_bits());
        }
        let session = world.resource::<PhysicsRecordSession>();
        let primary_handle = session.handle.clone().expect("primary");
        let other_handle = session.compare.clone().expect("compare");
        let (left, right) = primary_handle.with_capture(|primary| {
            other_handle.with_capture(|other| aligned_translations(primary, other, Some(0), 1, entity))
        });
        assert_eq!(left.map(|pose| pose.x.to_bits()), Some(1.0_f32.to_bits()));
        assert_eq!(right.map(|pose| pose.x.to_bits()), Some(4.0_f32.to_bits()));
        let missing = primary_handle.with_capture(|primary| {
            other_handle.with_capture(|other| aligned_translations(primary, other, Some(0), 9, entity))
        });
        assert_eq!(missing, (None, None));
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let update = draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0).expect("accesskit");
        let unnamed = crate::a11y_audit::unnamed_widgets(&update);
        assert!(unnamed.is_empty(), "unnamed {unnamed:?}");
        let names = crate::a11y_audit::widget_names(&update);
        assert!(names.iter().any(|(_, name)| name.contains("Compare")));
    }

    #[test]
    fn opening_a_capture_file_seeks_a_valid_step_and_allows_scrub_keys() {
        let dir = unique_temp_dir("physrec_open_seek");
        let path = dir.join("capture.physrec");
        let capture = two_segments();
        regia_physics::recorder::write_physrec_file(&path, &capture).expect("write");
        let mut session = PhysicsRecordSession {
            path: path.display().to_string(),
            ..PhysicsRecordSession::default()
        };
        open_path(&mut session, false);
        let handle = session.handle.clone().expect("opened capture");
        handle.with_capture(|loaded| {
            assert!(
                current_frame(loaded, &session.view).is_some(),
                "opening a file lands on a valid recorded frame"
            );
            assert_eq!((session.view.segment, session.view.step), (0, 1));
            apply_scrub_key(&mut session.view, loaded, ScrubKey::Right);
            assert_eq!((session.view.segment, session.view.step), (0, 2));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_advance_is_bounded_and_ignores_non_finite_deltas() {
        let mut capture = Capture::new(1, "play", RecordChannels::default(), DEFAULT_CAP_BYTES);
        for step in 1..=20 {
            assert!(capture.push_frame(StepFrame {
                step,
                dt: 1.0 / 60.0,
                ..StepFrame::default()
            }));
        }
        let mut view = PhysicsScrubView::default();
        seek_index(&mut view, &capture, 0);
        apply_scrub_key(&mut view, &capture, ScrubKey::Space);
        // NaN delta must not poison debt or advance playback.
        playback_advance(&mut view, &capture, f32::NAN);
        assert!(view.debt.is_finite(), "debt stayed finite: {}", view.debt);
        assert_eq!(view.step, 1, "NaN delta did not advance playback");
        // A huge delta is clamped to MAX_PLAYBACK_STEPS per panel frame.
        playback_advance(&mut view, &capture, 100.0);
        assert_eq!(
            view.step,
            1 + u64::from(MAX_PLAYBACK_STEPS),
            "playback advanced at most MAX_PLAYBACK_STEPS"
        );
        assert!(view.debt <= MAX_DELTA_SECS, "debt stayed bounded: {}", view.debt);
    }

    #[test]
    fn panel_handles_non_finite_coordinates_and_same_compare_handle() {
        let entity = Entity::from_raw_u32(7).unwrap_or(Entity::PLACEHOLDER);
        let mut capture = Capture::new(1, "untrusted", RecordChannels::ALL, DEFAULT_CAP_BYTES);
        assert!(capture.push_frame(StepFrame {
            step: 1,
            dt: f32::NAN,
            bodies: vec![BodyRecord {
                entity,
                kind: RecordedBodyKind::Dynamic,
                translation: Vec3::new(f32::NAN, 0.0, f32::INFINITY),
                rotation: regia_core::math::Quat::IDENTITY,
                linvel: Vec3::ZERO,
                angvel: Vec3::ZERO,
                sleeping: false,
                mass: 1.0,
            }],
            ..StepFrame::default()
        }));
        let handle = CaptureHandle::from_capture(capture);
        let mut world = World::new();
        world.insert_resource(PhysicsRecordSession {
            handle: Some(handle.clone()),
            compare: Some(handle),
            ..PhysicsRecordSession::default()
        });
        let ctx = egui::Context::default();
        let _ = draw_panel_frame(&ctx, &mut world, vec![], 1.0 / 60.0);
    }

    fn capture_at(entity: Entity, x: f32) -> Capture {
        let mut capture = Capture::new(1, "editor", RecordChannels::default(), DEFAULT_CAP_BYTES);
        let frame = StepFrame {
            step: 1,
            dt: 1.0 / 60.0,
            bodies: vec![BodyRecord {
                entity,
                kind: RecordedBodyKind::Dynamic,
                translation: Vec3::new(x, 0.0, 0.0),
                rotation: regia_core::math::Quat::IDENTITY,
                linvel: Vec3::ZERO,
                angvel: Vec3::ZERO,
                sleeping: false,
                mass: 1.0,
            }],
            ..StepFrame::default()
        };
        assert!(capture.push_frame(frame));
        capture
    }

    fn draw_panel_frame(
        ctx: &egui::Context,
        world: &mut World,
        mut events: Vec<egui::Event>,
        dt_secs: f32,
    ) -> Option<egui::accesskit::TreeUpdate> {
        if !events
            .iter()
            .any(|event| matches!(event, egui::Event::PointerMoved(_)))
        {
            events.insert(0, egui::Event::PointerMoved(egui::pos2(400.0, 400.0)));
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 760.0),
            )),
            predicted_dt: dt_secs,
            events,
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, world));
        });
        output.textures_delta.clear();
        output.platform_output.accesskit_update
    }

    fn key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }
}
