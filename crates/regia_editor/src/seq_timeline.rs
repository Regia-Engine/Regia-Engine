// SPDX-License-Identifier: MPL-2.0
//! The sequencer timeline of the Sequence Curves tab (ADR-7322, book `agents/seq-curve-panel.md`):
//! a dope sheet of every keyed track, a marker row, a cut row with the shot list's fades, and a
//! transport, on one time ruler.
//!
//! - **Dope sheet**: every float, vec3 and bool track is a row of keys (a vec3 track opens into
//!   x, y and z rows). Click, Shift-click and box-select keys across tracks; drag to move them in
//!   time (frame snap unless **Snap** is off), Alt-drag to scale them about the playhead (section
//!   ends too); Delete, copy and paste at the playhead (also into another sequence: the clipboard
//!   is the panel's; a section with either end selected copies whole);
//!   **Open in curve editor** shows a selected track's curve below. Each gesture is one undo
//!   entry, through `regia_framework::sequencer::edit::timeline::apply_key_batch`, validated on a
//!   copy, so a refused edit changes nothing.
//! - **Markers**: add at the playhead, drag, rename, payload, delete, CSV import and export
//!   (`marker_sheet`).
//! - **Cuts and fades**: the shot list of the panel's player (or the `ShotPlayer`'s loaded list,
//!   as the Shots panel edits it) as bars: add a cut at the playhead from the selected or active
//!   camera, move a cut, trim the last shot, delete a cut, set a shot's fades; the fade curve is
//!   drawn over the bars. `.shots.ron` keeps cuts and fades (ADR-268).
//! - **Transport**: play, reverse, pause, stop, loop, an in/out play range (panel state, never
//!   written to a file), timecode or frames, wheel zoom and drag pan, the playhead followed while
//!   playing; keys Space, J/K/L, Home/End and `,` `.` while the pointer is over the timeline and
//!   no text field has focus. The edit world runs no sequencer schedule, so the panel drives the
//!   player's clock itself ([`tick`]).
//!
//! - **Filter** ([`filter`], ADR-13620): a search box in the ruler's corner over track and
//!   binding names, and a menu beside it with kind toggles and **Selected** and **Keyed** switches,
//!   narrow the rows (and the authoring track list) without changing the sequence; view state, no
//!   undo entry.
//! - **Waveforms** ([`waveform`], ADR-13620): audio and spatial audio sections draw their sound's
//!   waveform from a min/max pyramid decoded once per sound, so it follows the zoom.
//! - **Drop to bind** (ADR-13620): an Outliner entity or a Content Browser prefab dropped on the
//!   timeline becomes a binding keyed at the drop time ([`crate::seq_tracks::bind_dropped`]).
//!
//! The agent methods `editor.seq_keys`, `editor.seq_marker_edit`, `editor.seq_cut_edit`,
//! `editor.seq_transport`, `editor.seq_timeline_state`, `editor.seq_track_filter` and
//! `editor.seq_waveform` run the same code (`editor.seq_drop` is the drop's).

use std::collections::BTreeSet;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::sequencer::edit::EditError;
use regia_framework::sequencer::edit::timeline::{
    CutEdit, CutPose, KeyBatch, KeyClip, KeyRef, MarkRef, apply_cut_edit, apply_key_batch, apply_mark_move,
    apply_mark_scale, apply_mark_scale_stretch, apply_mark_time, copy_marks, cut_times, fade_curve,
    import_marker_csv, key_time, key_times, mark_time, marks_in_box, new_shot_list, ripple_shift,
    ripple_shift_dropping, ripple_span, set_marker, snap_to_frame,
};
use regia_framework::sequencer::edit::tracks::{MarkerEdit, apply_marker_edit};
use regia_framework::sequencer::marker_sheet::markers_to_csv;
use regia_framework::sequencer::{Channel, Marker, Sequence, SequencePlayer};
use regia_framework::shots::{ShotPlayer, ShotSequence};
use regia_render::Camera;
use regia_scene::Transform;
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack, downcast_to};
use crate::seq_curve_panel::{SeqCurvePanel, player_of};
use crate::view_scroll::{self, ScrollView};
use crate::viewport_agent::Handler;

// Track list search, kind toggles and the selected/keyed switches (ADR-13620).
pub mod filter;
// Audio section waveforms: decoded peaks cached per sound, drawn at any zoom (ADR-13620).
pub mod waveform;
// Deterministic particle-effect track evaluation and `editor.seq_effect_state` (ADR-14895).
pub mod effects;
// Shot section thumbnails, preferences and derived-data cache (`editor.seq_shot_thumbs`, ADR-14895).
pub mod shot_thumbs;
// Phase-B synthesis path-track lane UI, speed profiles, verb table and saved constraints (ADR-15747).
pub mod path_lane;

pub use filter::{TrackFilter, track_kind, visible_tracks};

/// Height of one dope-sheet row, points.
pub const ROW_HEIGHT: f32 = 18.0;
/// Width of the track-name column, points.
pub const NAME_WIDTH: f32 = 160.0;
const RULER_HEIGHT: f32 = 20.0;
const MARKER_ROW: f32 = 22.0;
/// Compact height of the Cut row when thumbnails are off or no shot list is loaded.
pub const CUT_ROW: f32 = 26.0;
const KEY_RADIUS: f32 = 5.0;
const COMPONENTS: [&str; 3] = ["x", "y", "z"];

/// The visible time span: the time at the left edge and the zoom.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeView {
    /// Seconds at the left edge of the key area.
    pub start: f32,
    /// Points per second.
    pub pixels_per_second: f32,
}

impl Default for TimeView {
    fn default() -> Self {
        Self {
            start: 0.0,
            pixels_per_second: 100.0,
        }
    }
}

impl TimeView {
    /// The x of `time` in an area whose left edge is `left`.
    #[must_use]
    pub fn x(&self, left: f32, time: f32) -> f32 {
        left + (time - self.start) * self.pixels_per_second
    }

    /// The time at `x` in an area whose left edge is `left`.
    #[must_use]
    pub fn time(&self, left: f32, x: f32) -> f32 {
        self.start + (x - left) / self.pixels_per_second
    }

    /// Zooms by `factor` keeping `anchor` (seconds) where it is.
    pub fn zoom(&mut self, factor: f32, anchor: f32) {
        let pps = (self.pixels_per_second * factor).clamp(2.0, 20_000.0);
        let left_secs = anchor - self.start;
        self.start = anchor - left_secs * self.pixels_per_second / pps;
        self.pixels_per_second = pps;
    }
}

/// How the transport shows time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimeDisplay {
    /// `hh:mm:ss:ff` at the sequence's frame rate.
    #[default]
    Timecode,
    /// Frame numbers.
    Frames,
}

/// The transport: panel state only (never written to a file).
#[derive(Clone, Debug, PartialEq)]
pub struct Transport {
    /// The panel is advancing the clock.
    pub playing: bool,
    /// `1` forward, `-1` reverse (J).
    pub rate: f32,
    /// Wrap at the end of the play range instead of stopping.
    pub looping: bool,
    /// The in and out points, seconds (`None`: the whole sequence).
    pub range: Option<(f32, f32)>,
    /// Timecode or frames.
    pub display: TimeDisplay,
    /// Scroll the view to keep the playhead in sight while playing.
    pub follow: bool,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            playing: false,
            rate: 1.0,
            looping: false,
            range: None,
            display: TimeDisplay::Timecode,
            follow: true,
        }
    }
}

/// A running pointer gesture.
#[derive(Clone, Debug)]
enum Drag {
    /// Moving (or with `scale`, scaling about `pivot`) the selected marks (keys, section ends)
    /// from `origin`.
    Keys {
        origin: Sequence,
        marks: Vec<MarkRef>,
        start_time: f32,
        scale: bool,
        pivot: f32,
    },
    /// A selection box, screen points.
    Box {
        from: egui::Pos2,
        to: egui::Pos2,
        add: bool,
    },
    /// A marker being dragged.
    Marker(usize),
    /// A cut being dragged. With ripple on, every frame applies to `origin` (the shot list and
    /// sequence at the press), so each frame is one whole ripple from the press point.
    Cut { cut: usize, origin: Option<CutBase> },
    /// The end of a shot being dragged (with the same ripple origin as a cut).
    Trim { shot: usize, origin: Option<CutBase> },
    /// The sequence's end being dragged on the ruler: a crop or extension (its `length`), or with
    /// Alt a stretch of everything in it. Every frame applies to `origin` (the sequence at the
    /// press).
    SeqEnd { origin: Box<Sequence> },
    /// Scrubbing on the ruler.
    Scrub,
    /// Panning with the middle button.
    Pan,
}

/// Screen-space geometry of the timeline header rows drawn on the last frame (points).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimelineScreenRects {
    /// Time ruler rect.
    pub ruler: egui::Rect,
    /// Marker row rect.
    pub markers: egui::Rect,
    /// Camera cut / shot bar row rect.
    pub cuts: egui::Rect,
    /// Left x coordinate of the time axis in screen points.
    pub left: f32,
}

/// The timeline's state; one resource shared by the egui panel and the agent methods.
#[derive(Resource, Debug)]
pub struct SeqTimeline {
    /// The selected marks: keys of keyed tracks and the starts and ends of sections.
    pub selection: Vec<MarkRef>,
    /// The copied keys (survives a change of player, so keys paste into another sequence).
    pub clipboard: Option<KeyClip>,
    /// Vec3 tracks (by name) whose x, y and z rows are open.
    pub expanded: BTreeSet<String>,
    /// Snap drags to frames.
    pub snap: bool,
    /// Cut moves and trims shift everything after the edit point (the toolbar's **Ripple**).
    pub ripple: bool,
    /// A shortening ripple drops the keys, markers and section starts in the span it removes
    /// instead of refusing (the toolbar's **Drop**, KI-AU-015). Only read while `ripple` is on.
    pub ripple_drop: bool,
    /// A scale (the Alt-drag, the `scale` op without `stretch`) also stretches the content of a
    /// whole section, keeping all of it, instead of playing more or less of it (the toolbar's
    /// **Stretch**, KI-AU-015).
    pub scale_stretch: bool,
    /// Pan and zoom.
    pub view: TimeView,
    /// Play state.
    pub transport: Transport,
    /// The selected marker.
    pub marker: Option<usize>,
    /// The selected shot of the cut row.
    pub shot: Option<usize>,
    /// The project-relative path of the marker CSV buttons.
    pub csv_path: String,
    /// The last refused edit.
    pub error: Option<String>,
    /// The running pointer gesture's undo group.
    pub gesture: Option<u64>,
    /// Counts gestures, so two never merge.
    pub gestures: u64,
    /// Dope-sheet rows drawn last frame (the rest are scrolled out of view and skipped).
    pub rows_drawn: usize,
    /// Where last frame drew each visible mark (keys and section ends), screen points (pointer
    /// tests aim at these).
    pub(crate) key_points: Vec<(MarkRef, egui::Pos2)>,
    /// Where last frame drew the cut row and the left edge of its time axis, screen points
    /// (pointer tests aim cut and trim drags at these).
    pub(crate) cut_row: Option<(egui::Rect, f32)>,
    /// Full header geometry drawn last frame, for interactive UI tests.
    screen_rects: Option<TimelineScreenRects>,
    /// The focus and view of the keyboard list of marks under the dope sheet (ADR-10283).
    pub marks_list: crate::canvas_keys::ListKeys,
    /// The mark the keyboard list had focused last frame (the dope sheet rings it).
    marks_focus: Option<MarkRef>,
    drag: Option<Drag>,
    /// The track list's filter (view state: no undo entry, never saved).
    pub filter: TrackFilter,
    /// Audio waveforms already decoded for drawing, by sound name.
    pub waveforms: waveform::WaveCache,
    /// On-demand rendered shot thumbnails and per-shot stale tracking (view/cache state, never saved).
    pub shot_thumbs: shot_thumbs::ShotThumbCache,
    /// Where an item dragged over the timeline would drop, seconds, and the refusal (if any)
    /// shown with it; drawn as a line and cleared when the drag ends.
    pub(crate) drop_hover: Option<(f32, Option<String>)>,
}

impl Default for SeqTimeline {
    fn default() -> Self {
        Self {
            selection: Vec::new(),
            clipboard: None,
            expanded: BTreeSet::new(),
            snap: true,
            ripple: false,
            ripple_drop: false,
            scale_stretch: false,
            view: TimeView::default(),
            transport: Transport::default(),
            marker: None,
            shot: None,
            csv_path: String::new(),
            error: None,
            gesture: None,
            gestures: 0,
            rows_drawn: 0,
            key_points: Vec::new(),
            cut_row: None,
            screen_rects: None,
            marks_list: crate::canvas_keys::ListKeys::default(),
            marks_focus: None,
            drag: None,
            filter: TrackFilter::default(),
            waveforms: waveform::WaveCache::default(),
            shot_thumbs: shot_thumbs::ShotThumbCache::default(),
            drop_hover: None,
        }
    }
}

impl SeqTimeline {
    fn begin_gesture(&mut self) {
        self.gestures += 1;
        self.gesture = Some(self.gestures);
    }

    /// Screen-space rects of the timeline header (ruler, markers, cuts) from the last drawn frame.
    #[must_use]
    pub fn drawn_rects(&self) -> Option<TimelineScreenRects> {
        self.screen_rects
    }

    /// Screen-space centers of visible dope-sheet keys and section ends from the last drawn frame.
    #[must_use]
    pub fn drawn_key_points(&self) -> &[(MarkRef, egui::Pos2)] {
        &self.key_points
    }
}

fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, EditError> {
    Err(EditError {
        code,
        message: message.into(),
    })
}

/// One undo entry of a timeline edit of a sequence (keys, markers): the sequence before and
/// after. Edits of one pointer gesture merge.
pub struct SeqTimelineEdit {
    player: Entity,
    label: &'static str,
    before: Sequence,
    after: Sequence,
    gesture: Option<u64>,
}

impl EditorCommand for SeqTimelineEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::entity(
            crate::command::scope::SEQUENCE,
            self.player.to_bits(),
        )]
    }
    fn apply(&mut self, world: &mut World) {
        if let Some(mut player) = world.get_mut::<SequencePlayer>(self.player) {
            player.replace_sequence(self.after.clone());
        }
        crate::seq_tracks::refresh_preview(world);
    }

    fn revert(&mut self, world: &mut World) {
        if let Some(mut player) = world.get_mut::<SequencePlayer>(self.player) {
            player.replace_sequence(self.before.clone());
        }
        crate::seq_tracks::refresh_preview(world);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<SeqTimelineEdit>(next) else {
            return false;
        };
        if self.gesture.is_some() && self.gesture == next.gesture && self.player == next.player {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        match self.label {
            "Set sequence time" => tr!("ed-seq-timeline-undo", "Set sequence time"),
            _ => self.label.to_string(),
        }
    }
}

/// Where a shot list lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutHost {
    /// A sequence player's shot list (the camera takeover plays it).
    Player(Entity),
    /// The `ShotPlayer` resource's loaded sequence (`render.sequence`, the Shots panel).
    ShotPlayer,
}

impl CutHost {
    /// The undo history the shot list belongs to.
    fn scope(self) -> crate::command::HistoryScope {
        match self {
            Self::Player(player) => {
                crate::command::HistoryScope::entity(crate::command::scope::SEQUENCE, player.to_bits())
            }
            Self::ShotPlayer => crate::command::HistoryScope::only(crate::command::scope::SHOTS),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Player(_) => "player",
            Self::ShotPlayer => "shot_player",
        }
    }
}

fn shots_of(world: &World, host: CutHost) -> Option<ShotSequence> {
    match host {
        CutHost::Player(e) => world.get::<SequencePlayer>(e).and_then(|p| p.shots().cloned()),
        CutHost::ShotPlayer => world
            .get_resource::<ShotPlayer>()
            .and_then(|p| p.sequence().cloned()),
    }
}

fn put_shots(world: &mut World, host: CutHost, shots: Option<ShotSequence>) {
    match host {
        CutHost::Player(e) => {
            if let Some(mut player) = world.get_mut::<SequencePlayer>(e) {
                player.replace_shots(shots);
            }
        }
        CutHost::ShotPlayer => {
            if let Some(mut player) = world.get_resource_mut::<ShotPlayer>() {
                match shots {
                    Some(shots) => player.replace_sequence(shots),
                    None => player.clear(),
                }
            }
        }
    }
}

/// One undo entry of a cut or fade edit: the shot list before and after. Edits of one pointer
/// gesture merge. An entry on the `ShotPlayer`'s list belongs to the shot-list document it was
/// made on: once another list is opened (a new `crate::shot_document` generation) it does
/// nothing, so an undo never puts the old list into the new document (ADR-8730).
pub struct SeqCutsEdit {
    host: CutHost,
    before: Option<ShotSequence>,
    after: Option<ShotSequence>,
    gesture: Option<u64>,
    generation: u64,
}

impl SeqCutsEdit {
    fn current(&self, world: &World) -> bool {
        self.host != CutHost::ShotPlayer || crate::shot_document::generation(world) == self.generation
    }
}

impl EditorCommand for SeqCutsEdit {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![self.host.scope()]
    }
    fn apply(&mut self, world: &mut World) {
        if self.current(world) {
            put_shots(world, self.host, self.after.clone());
        }
    }

    fn revert(&mut self, world: &mut World) {
        if self.current(world) {
            put_shots(world, self.host, self.before.clone());
        }
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<SeqCutsEdit>(next) else {
            return false;
        };
        if self.gesture.is_some()
            && self.gesture == next.gesture
            && self.host == next.host
            && self.generation == next.generation
        {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        "Edit sequence cuts".to_string()
    }
}

fn push_undo(world: &mut World, command: Box<dyn EditorCommand>, gesture: Option<u64>) {
    let mut undo = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    if gesture.is_none() {
        undo.seal();
    }
    undo.push(command);
    if gesture.is_none() {
        undo.seal();
    }
}

/// Runs `edit` on a copy of the panel's player's sequence (the edit validates), swaps it in and
/// records one undo entry (merged within the timeline's running gesture).
fn edit_sequence<T>(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &SeqTimeline,
    label: &'static str,
    edit: impl FnOnce(&mut Sequence) -> Result<T, EditError>,
) -> Result<T, EditError> {
    let Some(entity) = player_of(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let Some(player) = world.get::<SequencePlayer>(entity) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let before = player.sequence().clone();
    let mut next = before.clone();
    let out = edit(&mut next)?;
    if next == before {
        return Ok(out);
    }
    // A locked track keeps its keys (`.seq.ron` v6, ADR-8105).
    regia_framework::sequencer::edit::tracks::check_locked(&before, &next)?;
    if let Some(mut player) = world.get_mut::<SequencePlayer>(entity) {
        player.replace_sequence(next.clone());
    }
    panel.player = Some(entity);
    crate::seq_tracks::refresh_preview(world);
    push_undo(
        world,
        Box::new(SeqTimelineEdit {
            player: entity,
            label,
            before,
            after: next,
            gesture: timeline.gesture,
        }),
        timeline.gesture,
    );
    Ok(out)
}

/// Applies a batch key edit to the panel's player as one undo entry (or part of the running
/// gesture's) and selects the keys it reports.
pub fn edit_keys(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    batch: &KeyBatch,
) -> Result<Vec<KeyRef>, EditError> {
    let label = match batch {
        KeyBatch::Move { .. } => "Move sequence keys",
        KeyBatch::Scale { .. } => "Scale sequence keys",
        KeyBatch::Delete { .. } => "Delete sequence keys",
        KeyBatch::Paste { .. } => "Paste sequence keys",
    };
    let selected = edit_sequence(world, panel, timeline, label, |s| apply_key_batch(s, batch))?;
    timeline.selection = selected.iter().map(|k| MarkRef::Key(*k)).collect();
    Ok(selected)
}

/// Moves the given marks (keys of keyed tracks, section starts and ends) by `delta` seconds as
/// one undo entry (or part of the running gesture's), on the validated copy the dope sheet and
/// the section strip share (`apply_mark_move`). Selects the marks at their new places. Codes:
/// those of `apply_mark_move` (`seq_keys_*`, `seq_section_*`).
pub fn edit_marks_move(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    marks: &[MarkRef],
    delta: f32,
) -> Result<Vec<MarkRef>, EditError> {
    let selected = edit_sequence(world, panel, timeline, "Move sequence keys", |s| {
        apply_mark_move(s, marks, delta)
    })?;
    timeline.selection.clone_from(&selected);
    Ok(selected)
}

/// Scales the given marks (keys, section starts and ends) about `pivot` by `factor` as one undo
/// entry (or part of the running gesture's), on one validated copy (`apply_mark_scale`): a section
/// with both ends selected stretches, one with one end selected trims it (with the timeline's
/// `scale_stretch` on, a whole section also keeps all its content: its rate follows). Selects the
/// marks at their new places. Codes: those of `apply_mark_scale` (`seq_keys_*`, `seq_section_*`).
pub fn edit_marks_scale(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    marks: &[MarkRef],
    pivot: f32,
    factor: f32,
) -> Result<Vec<MarkRef>, EditError> {
    let stretch = timeline.scale_stretch;
    let selected = edit_sequence(world, panel, timeline, "Scale sequence keys", |s| {
        if stretch {
            apply_mark_scale_stretch(s, marks, pivot, factor)
        } else {
            apply_mark_scale(s, marks, pivot, factor)
        }
    })?;
    timeline.selection.clone_from(&selected);
    Ok(selected)
}

/// `origin` with its end moved to `end` seconds (P-213, `.seq.ron` v7 `length`). A crop
/// (`stretch` false) sets the explicit length: shorter than the content cuts the rest off,
/// longer holds the last values. A stretch scales every time in the sequence about 0 by
/// `end / duration` (keys, section starts and ends with their content's rate, markers and
/// spawnable ranges) and keeps an explicit length at `end`. Code `seq_length_bad` for an end that
/// is not finite and positive, or a stretch of an empty sequence.
///
/// # Errors
/// `seq_length_bad`, and those of the stretch's mark scaling (`seq_keys_*`, `seq_section_*`).
pub fn resize_sequence(origin: &Sequence, end: f32, stretch: bool) -> Result<Sequence, EditError> {
    if !end.is_finite() || end <= 0.0 {
        return refuse(
            "seq_length_bad",
            format!("the end must be a positive number of seconds, not {end}"),
        );
    }
    let mut next = origin.clone();
    if !stretch {
        next.length = Some(end);
        return Ok(next);
    }
    let duration = origin.duration() as f32;
    if duration <= 0.0 {
        return refuse("seq_length_bad", "an empty sequence has nothing to stretch");
    }
    let factor = end / duration;
    let marks = mark_list(&next, &rows(&next, &BTreeSet::new()));
    if !marks.is_empty() {
        apply_mark_scale_stretch(&mut next, &marks, 0.0, factor)?;
    }
    for marker in &mut next.markers {
        marker.time *= factor;
    }
    for spawnable in &mut next.spawnables {
        spawnable.start *= factor;
        if let Some(stop) = spawnable.end.as_mut() {
            *stop *= factor;
        }
    }
    if next.length.is_some() {
        next.length = Some(end);
    }
    Ok(next)
}

/// Moves the end of the panel's sequence to `end` seconds ([`resize_sequence`] from `origin`,
/// default the current sequence) as one undo entry (or part of the running gesture's); `end`
/// `None` clears the explicit length (the derived length of the content again). Answers the new
/// duration.
///
/// # Errors
/// `seq_curve_no_player`, and those of [`resize_sequence`].
pub fn edit_sequence_length(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &SeqTimeline,
    origin: Option<&Sequence>,
    end: Option<f32>,
    stretch: bool,
) -> Result<f32, EditError> {
    let label = match (end, stretch) {
        (None, _) => "Clear sequence length",
        (Some(_), false) => "Resize sequence",
        (Some(_), true) => "Stretch sequence",
    };
    edit_sequence(world, panel, timeline, label, |s| {
        let base = origin.cloned().unwrap_or_else(|| s.clone());
        *s = match end {
            Some(end) => resize_sequence(&base, end, stretch)?,
            None => Sequence { length: None, ..base },
        };
        Ok(s.duration() as f32)
    })
}

/// The panel's player, its clock and its sequence.
fn player_state(world: &mut World, panel: &SeqCurvePanel) -> Option<(Entity, f32, Sequence, f32)> {
    let entity = player_of(world, panel)?;
    let player = world.get::<SequencePlayer>(entity)?;
    Some((
        entity,
        player.time() as f32,
        player.sequence().clone(),
        player.duration() as f32,
    ))
}

fn fps_of(sequence: &Sequence) -> f32 {
    if sequence.fps.is_finite() && sequence.fps > 0.0 {
        sequence.fps
    } else {
        30.0
    }
}

/// `time` as `hh:mm:ss:ff` at `fps`.
#[must_use]
pub fn timecode(time: f32, fps: f32) -> String {
    let fps_whole = fps.round().max(1.0) as u64;
    let frames = (f64::from(time.max(0.0)) * f64::from(fps)).round() as u64;
    let (seconds, frame) = (frames / fps_whole, frames % fps_whole);
    format!(
        "{:02}:{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60,
        frame
    )
}

// ---------------------------------------------------------------- markers

/// One marker edit of the timeline.
#[derive(Clone, Debug, PartialEq)]
pub enum MarkerOp {
    /// Add a marker (default name `marker<n>`) at `time` with `payload`.
    Add {
        /// The name (`None`: the next free `marker<n>`).
        name: Option<String>,
        /// Seconds.
        time: f32,
        /// The payload.
        payload: String,
    },
    /// Move marker `index` to `time`.
    Move {
        /// Marker index.
        index: usize,
        /// Seconds.
        time: f32,
    },
    /// Rename marker `index`.
    Rename {
        /// Marker index.
        index: usize,
        /// The new unique name.
        name: String,
    },
    /// Set marker `index`'s payload.
    Payload {
        /// Marker index.
        index: usize,
        /// The payload.
        payload: String,
    },
    /// Remove marker `index`.
    Delete {
        /// Marker index.
        index: usize,
    },
    /// Replace the markers from a marker CSV.
    ImportCsv {
        /// The sheet.
        csv: String,
    },
}

/// Parses exact timeline input: seconds (`s`), whole frames (`f`) or `hh:mm:ss:ff`.
/// Bare values use `display`; frame conversion uses `fps`. Invalid, negative and
/// non-finite input returns `seq_time_bad_text`.
pub fn parse_time_text(text: &str, fps: f32, display: TimeDisplay) -> Result<f32, EditError> {
    let bad = || EditError {
        code: "seq_time_bad_text",
        message: tr!(
            "ed-seq-timeline-invalid",
            "Enter nonnegative seconds, whole frames with f, or hh:mm:ss:ff at the sequence frame rate"
        ),
    };
    if !fps.is_finite() || fps <= 0.0 {
        return Err(bad());
    }
    let text = text.trim();
    let seconds = if text.contains(':') {
        let parts: Vec<_> = text.split(':').collect();
        if parts.len() != 4
            || parts
                .iter()
                .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(bad());
        }
        let mut values = [0u64; 4];
        for (out, part) in values.iter_mut().zip(parts) {
            *out = part.parse().map_err(|_| bad())?;
        }
        let [h, m, s, f] = values;
        let nominal = f64::from(fps).round().max(1.0);
        if m >= 60 || s >= 60 || f as f64 >= nominal {
            return Err(bad());
        }
        (((h as f64 * 60.0 + m as f64) * 60.0 + s as f64) * nominal + f as f64) / f64::from(fps)
    } else {
        let (value, frames) = if let Some(value) = text.strip_suffix('f') {
            (value.trim(), true)
        } else if let Some(value) = text.strip_suffix('s') {
            (value.trim(), false)
        } else {
            (text, display == TimeDisplay::Frames)
        };
        if frames && (value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit())) {
            return Err(bad());
        }
        let value: f64 = value.parse().map_err(|_| bad())?;
        if frames { value / f64::from(fps) } else { value }
    };
    if !(0.0..=f64::from(f32::MAX)).contains(&seconds) {
        return Err(bad());
    }
    Ok(seconds as f32)
}

/// Sets exactly one selected key or section endpoint's time without frame snapping.
/// A refused edit leaves both the document and undo stack unchanged. Codes:
/// `seq_time_selection`, `seq_keys_bad_key`, and the existing key/section edit codes.
pub fn edit_mark_time(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    marks: &[MarkRef],
    time: f32,
) -> Result<(), EditError> {
    let [mark] = marks else {
        return refuse(
            "seq_time_selection",
            tr!(
                "ed-seq-timeline-selection",
                "Select one key or section endpoint for an exact time edit"
            ),
        );
    };
    let gesture = timeline.gesture.take();
    let selected = edit_sequence(world, panel, timeline, "Set sequence time", |sequence| {
        apply_mark_time(sequence, *mark, time)
    });
    timeline.gesture = gesture;
    timeline.selection = selected?;
    Ok(())
}

#[derive(Clone)]
struct TimeDraft {
    text: String,
    dirty: bool,
    invalid: bool,
    last_frame: u64,
}

/// One draft per player, selection and display mode, committed once on Enter or focus loss.
fn exact_time_field(
    ui: &mut egui::Ui,
    id: egui::Id,
    label: &str,
    time: f32,
    fps: f32,
    display: TimeDisplay,
) -> Option<Result<f32, EditError>> {
    let id = id.with(display == TimeDisplay::Frames);
    let frame = ui.ctx().cumulative_frame_nr();
    let mut draft = ui
        .data(|d| d.get_temp::<TimeDraft>(id))
        .filter(|draft| draft.last_frame.saturating_add(1) >= frame)
        .unwrap_or_else(|| TimeDraft {
            text: {
                let shown = show_time(time, fps, display);
                if parse_time_text(&shown, fps, display).is_ok_and(|parsed| parsed == time) {
                    shown
                } else {
                    format!("{time}s")
                }
            },
            dirty: false,
            invalid: false,
            last_frame: frame,
        });
    draft.last_frame = frame;
    ui.label(label);
    let widget_id = id.with("widget");
    let cancel = ui.memory(|memory| memory.has_focus(widget_id))
        && ui.input(|input| input.key_pressed(egui::Key::Escape));
    let response = ui.add(
        crate::controls::floor_singleline(ui, &mut draft.text)
            .id(widget_id)
            .desired_width(ui.spacing().interact_size.x * 8.0),
    );
    let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, label).on_hover_text(tr!(
        "ed-seq-timeline-help",
        "Seconds (s), whole frames (f), or hh:mm:ss:ff. Enter or leave the field to apply; Escape cancels"
    ));
    draft.dirty |= response.changed();
    if cancel
        || ((response.has_focus() || response.lost_focus()) && ui.input(|i| i.key_pressed(egui::Key::Escape)))
    {
        response.surrender_focus();
        ui.data_mut(|d| d.remove::<TimeDraft>(id));
        return None;
    }
    let commit = draft.dirty
        && (response.lost_focus() || (response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))));
    let out = commit.then(|| parse_time_text(&draft.text, fps, display));
    if let Some(result) = &out {
        draft.dirty = false;
        draft.invalid = result.is_err();
    }
    if response.has_focus() || draft.dirty || draft.invalid || out.is_some() {
        ui.data_mut(|d| d.insert_temp(id, draft));
    } else {
        ui.data_mut(|d| d.remove::<TimeDraft>(id));
    }
    out
}

fn finish_time_field(ui: &egui::Ui, id: egui::Id, timeline: &mut SeqTimeline, result: Result<(), EditError>) {
    let id = id.with(timeline.transport.display == TimeDisplay::Frames);
    if result.is_err() {
        if let Some(mut draft) = ui.data(|d| d.get_temp::<TimeDraft>(id)) {
            draft.invalid = true;
            ui.data_mut(|d| d.insert_temp(id, draft));
        }
    } else {
        ui.data_mut(|d| d.remove::<TimeDraft>(id));
    }
    keep(timeline, result);
}

fn exact_time_properties(
    ui: &mut egui::Ui,
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    sequence: &Sequence,
    fps: f32,
) {
    let Some(player) = player_of(world, panel) else {
        return;
    };
    let Some(&mark) = timeline.selection.first() else {
        return;
    };
    if timeline.selection.len() > 1
        && !timeline.selection.iter().all(|other| match (mark, *other) {
            (
                MarkRef::SectionEnd {
                    track: a, index: i, ..
                },
                MarkRef::SectionEnd {
                    track: b, index: j, ..
                },
            ) => a == b && i == j,
            _ => false,
        })
    {
        return;
    }
    let marks = match mark {
        MarkRef::Key(_) => vec![mark],
        MarkRef::SectionEnd { track, index, .. } => vec![
            MarkRef::SectionEnd {
                track,
                index,
                end: false,
            },
            MarkRef::SectionEnd {
                track,
                index,
                end: true,
            },
        ],
    };
    ui.horizontal_wrapped(|ui| {
        for mark in marks {
            let Some(time) = mark_time(sequence, mark) else {
                continue;
            };
            let label = match mark {
                MarkRef::Key(_) => tr!("ed-seq-timeline-key", "Key time"),
                MarkRef::SectionEnd { end: false, .. } => tr!("ed-seq-timeline-start", "Section start"),
                MarkRef::SectionEnd { end: true, .. } => tr!("ed-seq-timeline-end", "Section end"),
            };
            let id = egui::Id::new(("seq_exact_mark", player, mark));
            if let Some(time) = exact_time_field(ui, id, &label, time, fps, timeline.transport.display) {
                let result = time.and_then(|time| edit_mark_time(world, panel, timeline, &[mark], time));
                finish_time_field(ui, id, timeline, result);
            }
        }
    });
}

fn free_marker_name(sequence: &Sequence) -> String {
    let mut n = sequence.markers.len() + 1;
    loop {
        let name = format!("marker{n}");
        if sequence.markers.iter().all(|m| m.name != name) {
            return name;
        }
        n += 1;
    }
}

/// Applies a marker edit as one undo entry (or part of the running gesture's). Returns the
/// marker's index (the marker count after an import). Codes: `seq_curve_no_player`, the
/// `seq_marker_*` codes of the edit.
pub fn edit_marker(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    op: MarkerOp,
) -> Result<usize, EditError> {
    let out = edit_sequence(world, panel, timeline, "Edit sequence markers", |s| match op {
        MarkerOp::Add { name, time, payload } => {
            let name = name.unwrap_or_else(|| free_marker_name(s));
            apply_marker_edit(
                s,
                MarkerEdit::Add {
                    at: None,
                    marker: Marker { name, time, payload },
                },
            )
        }
        MarkerOp::Move { index, time } => set_marker(s, index, Some(time), None),
        MarkerOp::Rename { index, name } => apply_marker_edit(s, MarkerEdit::Rename { index, name }),
        MarkerOp::Payload { index, payload } => set_marker(s, index, None, Some(&payload)),
        MarkerOp::Delete { index } => apply_marker_edit(s, MarkerEdit::Remove { index }),
        MarkerOp::ImportCsv { csv } => import_marker_csv(s, &csv),
    })?;
    Ok(out)
}

/// The panel's player's markers as a marker CSV (`marker_sheet`).
pub fn export_markers(world: &mut World, panel: &SeqCurvePanel) -> Result<String, EditError> {
    let Some((_, _, sequence, _)) = player_state(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    Ok(markers_to_csv(&sequence.markers))
}

/// `path` under the project root, ending in `.csv`, without `..`. Codes: `seq_marker_bad_path`,
/// `seq_curve_no_project`.
fn csv_file(world: &World, path: &str) -> Result<std::path::PathBuf, EditError> {
    let relative = std::path::Path::new(path);
    if !path.ends_with(".csv")
        || !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
    {
        return refuse(
            "seq_marker_bad_path",
            format!("`{path}` must be a project-relative .csv path without `..`"),
        );
    }
    let Some(root) = crate::seq_curve_panel::project_root(world) else {
        return refuse("seq_curve_no_project", "no project is open");
    };
    Ok(root.join(relative))
}

/// Writes the markers CSV to a project file (atomic). Codes: those of [`export_markers`],
/// `seq_marker_bad_path`, `seq_curve_no_project`, `seq_marker_io`.
pub fn export_markers_to(world: &mut World, panel: &SeqCurvePanel, path: &str) -> Result<String, EditError> {
    let csv = export_markers(world, panel)?;
    let file = csv_file(world, path)?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| EditError {
            code: "seq_marker_io",
            message: format!("cannot create {}: {e}", dir.display()),
        })?;
    }
    crate::level_io::write_atomic(&file, csv.as_bytes()).map_err(|message| EditError {
        code: "seq_marker_io",
        message,
    })?;
    Ok(csv)
}

/// Reads a project marker CSV. Codes: `seq_marker_bad_path`, `seq_curve_no_project`,
/// `seq_marker_io`.
pub fn read_marker_csv(world: &World, path: &str) -> Result<String, EditError> {
    let file = csv_file(world, path)?;
    std::fs::read_to_string(&file).map_err(|e| EditError {
        code: "seq_marker_io",
        message: format!("cannot read {path}: {e}"),
    })
}

// ---------------------------------------------------------------- cuts

/// The shot list the cut row edits: the panel's player's own list, else the `ShotPlayer`'s
/// loaded one.
pub fn cut_host(world: &mut World, panel: &SeqCurvePanel) -> Option<CutHost> {
    let player = player_of(world, panel);
    if let Some(e) = player
        && world
            .get::<SequencePlayer>(e)
            .is_some_and(|p| p.shots().is_some())
    {
        return Some(CutHost::Player(e));
    }
    if world
        .get_resource::<ShotPlayer>()
        .is_some_and(|p| p.sequence().is_some())
    {
        return Some(CutHost::ShotPlayer);
    }
    player.map(CutHost::Player)
}

/// The pose of `camera`, else of the primary selected entity when it is a camera, else of the
/// active camera (the highest `order`, then the lowest id).
pub fn camera_pose(world: &mut World, camera: Option<Entity>) -> Result<CutPose, EditError> {
    let selected = world
        .get_resource::<crate::selection::Selection>()
        .and_then(crate::selection::Selection::primary)
        .filter(|e| world.get::<Camera>(*e).is_some());
    let entity = match camera.or(selected) {
        Some(e) => Some(e),
        None => {
            let mut query = world.query::<(Entity, &Camera)>();
            query
                .iter(world)
                .min_by_key(|(e, c)| (std::cmp::Reverse(c.order), e.to_bits()))
                .map(|(e, _)| e)
        }
    };
    let Some(entity) = entity else {
        return refuse("seq_cut_no_camera", "no camera to cut to: select one or add one");
    };
    let (Some(camera), Some(transform)) = (world.get::<Camera>(entity), world.get::<Transform>(entity))
    else {
        return refuse(
            "seq_cut_no_camera",
            format!("entity {} is not a camera", entity.to_bits()),
        );
    };
    Ok(CutPose {
        position: transform.translation.to_array(),
        rotation: transform.rotation.normalize().to_array(),
        fov_degrees: camera.fov_y.to_degrees().clamp(1.0, 170.0),
    })
}

/// One undo entry of a ripple edit (ADR-8640): the shot list and the sequence before and after,
/// so one undo restores both. Frames of one pointer gesture merge.
pub struct SeqRippleEdit {
    host: CutHost,
    player: Entity,
    shots_before: Option<ShotSequence>,
    shots_after: Option<ShotSequence>,
    sequence_before: Sequence,
    sequence_after: Sequence,
    gesture: Option<u64>,
    /// The shot-list document generation the entry was made on (see [`SeqCutsEdit`]): on the
    /// `ShotPlayer`'s list, an entry from an older document does nothing (ADR-8730).
    generation: u64,
}

impl SeqRippleEdit {
    fn current(&self, world: &World) -> bool {
        self.host != CutHost::ShotPlayer || crate::shot_document::generation(world) == self.generation
    }
}

impl EditorCommand for SeqRippleEdit {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        let sequence =
            crate::command::HistoryScope::entity(crate::command::scope::SEQUENCE, self.player.to_bits());
        let shots = self.host.scope();
        if shots == sequence {
            vec![sequence]
        } else {
            vec![sequence, shots]
        }
    }
    fn apply(&mut self, world: &mut World) {
        if !self.current(world) {
            return;
        }
        put_shots(world, self.host, self.shots_after.clone());
        if let Some(mut player) = world.get_mut::<SequencePlayer>(self.player) {
            player.replace_sequence(self.sequence_after.clone());
        }
        crate::seq_tracks::refresh_preview(world);
    }

    fn revert(&mut self, world: &mut World) {
        if !self.current(world) {
            return;
        }
        put_shots(world, self.host, self.shots_before.clone());
        if let Some(mut player) = world.get_mut::<SequencePlayer>(self.player) {
            player.replace_sequence(self.sequence_before.clone());
        }
        crate::seq_tracks::refresh_preview(world);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<SeqRippleEdit>(next) else {
            return false;
        };
        if self.gesture.is_some()
            && self.gesture == next.gesture
            && self.host == next.host
            && self.generation == next.generation
        {
            self.shots_after = next.shots_after.clone();
            self.sequence_after = next.sequence_after.clone();
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        "Ripple sequence cuts".to_string()
    }
}

/// Applies a cut edit to the cut row's shot list as one undo entry (or part of the running
/// gesture's). An add with no shot list creates one on the panel's player: one still shot of the
/// camera lasting the sequence, cut at `time` when `time` is inside it. With the edit's `ripple`
/// on, the panel player's keys and markers after the edge's old place ([`ripple_span`]) shift by
/// the edit's delta too, on the copy, and the whole edit lands as one undo entry
/// ([`SeqRippleEdit`]); a refused shift refuses the edit and changes nothing. An edit that does
/// not ripple is a plain cut entry (no sequence snapshot). Returns the edited shot. Codes:
/// `seq_curve_no_player`, `seq_cut_no_camera`, the `seq_cut_*` codes of the edit, and the
/// `seq_keys_*` and `seq_ripple_keys_in_span` codes of the ripple shift.
pub fn edit_cuts(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    edit: &CutEdit,
) -> Result<usize, EditError> {
    edit_cuts_from(world, panel, timeline, edit, None)
}

/// The shot list and sequence a rippling pointer drag started from.
type CutBase = (Option<ShotSequence>, Sequence);

/// [`edit_cuts`], with the edit applied to `base` (a rippling drag's press state) rather than to
/// the current shot list and sequence: each drag frame is one whole ripple from the press, so the
/// result does not depend on the mouse speed. The undo entry still runs
/// from the current state, so the gesture's merged entry runs from the press to the last frame;
/// a refused frame leaves the last good one.
fn edit_cuts_from(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    edit: &CutEdit,
    base: Option<&CutBase>,
) -> Result<usize, EditError> {
    let Some(host) = cut_host(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player or loaded shot list");
    };
    let before = shots_of(world, host);
    let input = base.map_or_else(|| before.clone(), |(shots, _)| shots.clone());
    let ripple = input.as_ref().and_then(|list| ripple_span(list, edit));
    let player = player_of(world, panel);
    let sequence_before = player
        .and_then(|e| world.get::<SequencePlayer>(e))
        .map(|p| p.sequence().clone());
    let sequence_input = match base {
        Some((_, sequence)) => sequence_before.as_ref().map(|_| sequence.clone()),
        None => sequence_before.clone(),
    };
    let (next, index) = match (&input, edit) {
        (Some(list), _) => {
            let mut next = list.clone();
            let index = apply_cut_edit(&mut next, edit)?;
            (next, index)
        }
        (None, CutEdit::Add { time, pose, .. }) => {
            let length = player_state(world, panel).map_or(0.0, |(_, _, s, d)| d.max(1.0 / fps_of(&s)));
            let fps = player_state(world, panel).map_or(30.0, |(_, _, s, _)| fps_of(&s));
            let mut next = new_shot_list(*pose, length.max(*time + 1.0 / fps), fps)?;
            let index = if *time > 0.0 {
                apply_cut_edit(&mut next, edit)?
            } else {
                0
            };
            (next, index)
        }
        (None, _) => return refuse("seq_cut_no_shots", "the player has no shot list: add a cut first"),
    };
    // The ripple's sequence shift is prepared on a copy first: it must land for the edit to.
    let sequence_after = match (sequence_input, ripple) {
        (Some(sequence), Some((point, delta))) => {
            let mut shifted = sequence.clone();
            if timeline.ripple_drop {
                ripple_shift_dropping(&mut shifted, point, delta)?;
            } else {
                ripple_shift(&mut shifted, point, delta)?;
            }
            // A ripple never moves a locked track's keys (`.seq.ron` v6, ADR-8105).
            regia_framework::sequencer::edit::tracks::check_locked(&sequence, &shifted)?;
            Some(shifted)
        }
        (sequence, None) => sequence,
        (None, Some(_)) => None,
    };
    if before.as_ref() == Some(&next) && sequence_after == sequence_before {
        return Ok(index);
    }
    put_shots(world, host, Some(next.clone()));
    timeline.shot = Some(index);
    let generation = crate::shot_document::generation(world);
    // Only a rippling edit (or a frame of a rippling drag, which may put the press state's
    // sequence back) snapshots the sequence.
    let rippling = ripple.is_some() || base.is_some();
    match (player, sequence_after) {
        (Some(entity), Some(after)) if rippling => {
            if let Some(mut p) = world.get_mut::<SequencePlayer>(entity) {
                p.replace_sequence(after.clone());
            }
            panel.player = Some(entity);
            crate::seq_tracks::refresh_preview(world);
            push_undo(
                world,
                Box::new(SeqRippleEdit {
                    host,
                    player: entity,
                    shots_before: before,
                    shots_after: Some(next),
                    sequence_before: sequence_before.unwrap_or_default(),
                    sequence_after: after,
                    gesture: timeline.gesture,
                    generation,
                }),
                timeline.gesture,
            );
        }
        _ => push_undo(
            world,
            Box::new(SeqCutsEdit {
                host,
                before,
                after: Some(next),
                gesture: timeline.gesture,
                generation,
            }),
            timeline.gesture,
        ),
    }
    Ok(index)
}

// ---------------------------------------------------------------- transport

/// One transport command.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransportOp {
    /// Play forward (L).
    Play,
    /// Play in reverse (J).
    Reverse,
    /// Pause (K).
    Pause,
    /// Play or pause (Space).
    Toggle,
    /// Pause and go to the play range's start.
    Stop,
    /// Go to a time, seconds.
    Seek(f32),
    /// Step frames (`,` back, `.` forward); pauses.
    Step(i32),
    /// The play range's start (Home).
    Home,
    /// The play range's end (End).
    End,
    /// Loop on or off.
    Loop(bool),
    /// The in and out points (`None` clears them).
    Range(Option<(f32, f32)>),
    /// Timecode or frames.
    Display(TimeDisplay),
    /// Snap drags to frames on or off (panel state).
    Snap(bool),
    /// Keep the playhead in view while playing, on or off.
    Follow(bool),
    /// Advance the clock by a delta, seconds (what each frame of the panel does while playing).
    Tick(f32),
}

fn seek_all(world: &mut World, entity: Entity, time: f32) {
    seek_all_with(world, entity, time, false);
}

/// [`seek_all`]; `silent` (transport Stop) holds the preview's voices at the player's new time
/// before the preview re-applies there, so a sound section under the new playhead starts no voice
/// (KI-AU-015).
fn seek_all_with(world: &mut World, entity: Entity, time: f32, silent: bool) {
    if let Some(mut player) = world.get_mut::<SequencePlayer>(entity) {
        player.seek(f64::from(time));
    }
    if silent {
        let at = world.get::<SequencePlayer>(entity).map(SequencePlayer::time);
        crate::seq_tracks::hold_sounds_at(world, at);
    }
    let follows = world
        .get::<SequencePlayer>(entity)
        .is_some_and(|p| p.shots().is_none());
    if follows && let Some(mut shots) = world.get_resource_mut::<ShotPlayer>() {
        shots.seek(f64::from(time));
    }
    crate::seq_tracks::refresh_preview(world);
}

/// Advances a playing transport by `dt` seconds: wraps in the play range when looping, else stops
/// at its end (or start, in reverse). Returns the new time.
pub fn tick(world: &mut World, panel: &SeqCurvePanel, timeline: &mut SeqTimeline, dt: f32) -> Option<f32> {
    let (entity, time, _, duration) = player_state(world, panel)?;
    if !timeline.transport.playing || !dt.is_finite() {
        return Some(time);
    }
    let (lo, hi) = timeline.transport.range.unwrap_or((0.0, duration));
    let span = hi - lo;
    let mut next = time + dt * timeline.transport.rate;
    if timeline.transport.rate > 0.0 && next >= hi {
        if timeline.transport.looping && span > 0.0 {
            next = lo + (next - hi) % span;
        } else {
            next = hi;
            timeline.transport.playing = false;
        }
    } else if timeline.transport.rate < 0.0 && next <= lo {
        if timeline.transport.looping && span > 0.0 {
            next = hi - (lo - next) % span;
        } else {
            next = lo;
            timeline.transport.playing = false;
        }
    }
    // Playing on: the preview's voices inside their sections keep playing (ADR-8940); reverse
    // play is silent.
    if timeline.transport.rate < 0.0 {
        crate::seq_tracks::mark_reverse_step(world);
    } else {
        crate::seq_tracks::mark_play_step(world);
    }
    seek_all(world, entity, next);
    if !timeline.transport.playing {
        // A non-looping play reached its end: the preview's voices stop with it.
        crate::seq_tracks::hold_sounds(world);
    }
    Some(next)
}

/// Runs a transport command. Codes: `seq_curve_no_player`, `seq_transport_bad_range` (in not
/// before out, a negative or non-finite point), `seq_transport_bad_time`.
pub fn transport(
    world: &mut World,
    panel: &SeqCurvePanel,
    timeline: &mut SeqTimeline,
    op: TransportOp,
) -> Result<f32, EditError> {
    let Some((entity, time, sequence, duration)) = player_state(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let fps = fps_of(&sequence);
    let (lo, hi) = timeline.transport.range.unwrap_or((0.0, duration));
    let t = &mut timeline.transport;
    let seek = match op {
        TransportOp::Play | TransportOp::Reverse => {
            let forward = op == TransportOp::Play;
            t.rate = if t.playing {
                regia_audio::next_shuttle_speed(t.rate, forward)
            } else if forward {
                1.0
            } else {
                -1.0
            };
            t.playing = true;
            // From the far end of the range, start over.
            if t.rate > 0.0 && time >= hi {
                Some(lo)
            } else if t.rate < 0.0 && time <= lo {
                Some(hi)
            } else {
                None
            }
        }
        TransportOp::Pause => {
            t.playing = false;
            None
        }
        TransportOp::Toggle => {
            if t.playing {
                t.playing = false;
                None
            } else {
                t.playing = true;
                t.rate = 1.0;
                (time >= hi).then_some(lo)
            }
        }
        TransportOp::Stop => {
            t.playing = false;
            Some(lo)
        }
        TransportOp::Seek(at) => {
            if !at.is_finite() {
                return refuse("seq_transport_bad_time", format!("time {at} must be finite"));
            }
            Some(at.clamp(0.0, duration.max(0.0)))
        }
        TransportOp::Step(frames) => {
            t.playing = false;
            let frame = (f64::from(time) * f64::from(fps)).round() + f64::from(frames);
            Some(((frame / f64::from(fps)) as f32).clamp(0.0, duration.max(0.0)))
        }
        TransportOp::Home => Some(lo),
        TransportOp::End => Some(hi),
        TransportOp::Loop(on) => {
            t.looping = on;
            None
        }
        TransportOp::Range(range) => {
            if let Some((a, b)) = range
                && !(a.is_finite() && b.is_finite() && a >= 0.0 && a < b)
            {
                return refuse(
                    "seq_transport_bad_range",
                    format!("in {a} must be zero or more and before out {b}"),
                );
            }
            t.range = range;
            None
        }
        TransportOp::Display(display) => {
            t.display = display;
            None
        }
        TransportOp::Follow(on) => {
            t.follow = on;
            None
        }
        TransportOp::Snap(on) => {
            timeline.snap = on;
            None
        }
        TransportOp::Tick(dt) => {
            if !(dt.is_finite() && dt >= 0.0) {
                return refuse("seq_transport_bad_time", format!("dt {dt} must be zero or more"));
            }
            return Ok(tick(world, panel, timeline, dt).unwrap_or(time));
        }
    };
    if let Some(at) = seek {
        seek_all_with(world, entity, at, op == TransportOp::Stop);
    }
    // Pause, Stop and Space/K off stop the preview's voices with the clock; Play starts them
    // again at the playhead.
    if matches!(op, TransportOp::Pause | TransportOp::Stop | TransportOp::Toggle)
        && !timeline.transport.playing
    {
        crate::seq_tracks::hold_sounds(world);
    }
    Ok(seek.unwrap_or(time))
}

/// Sets the timeline transport to a signed shuttle speed (`-4..=4`; `0` pauses).
///
/// # Errors
/// `seq_curve_no_player` when no player exists, or `seq_transport_bad_speed` when `speed` is
/// non-finite or outside `[-4, 4]`.
pub fn transport_shuttle(
    world: &mut World,
    panel: &SeqCurvePanel,
    timeline: &mut SeqTimeline,
    speed: f32,
) -> Result<f32, EditError> {
    let Some((entity, time, _, duration)) = player_state(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    if !speed.is_finite() || speed.abs() > regia_audio::MAX_SHUTTLE_SPEED {
        return refuse(
            "seq_transport_bad_speed",
            format!("shuttle speed {speed} must be in -4..=4"),
        );
    }
    if speed != 0.0 && speed.abs() < regia_audio::MIN_SHUTTLE_SPEED {
        return refuse(
            "seq_transport_bad_speed",
            format!("nonzero shuttle speed {speed} must be at least 0.25x in magnitude"),
        );
    }
    let (lo, hi) = timeline.transport.range.unwrap_or((0.0, duration));
    if speed == 0.0 {
        timeline.transport.playing = false;
        crate::seq_tracks::hold_sounds(world);
        return Ok(time);
    }
    timeline.transport.rate = speed;
    timeline.transport.playing = true;
    let seek = if speed > 0.0 && time >= hi {
        Some(lo)
    } else if speed < 0.0 && time <= lo {
        Some(hi)
    } else {
        None
    };
    if let Some(at) = seek {
        seek_all(world, entity, at);
    }
    Ok(seek.unwrap_or(time))
}

// ---------------------------------------------------------------- rows

/// One dope-sheet row: a keyed track, or one component of an open vec3 track.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// Track index.
    pub track: usize,
    /// `Some(c)` for component `c` of an open vec3 track.
    pub component: Option<usize>,
    /// What the name column shows.
    pub label: String,
    /// `true` for a vec3 track's own row (it opens and closes).
    pub opens: bool,
}

/// The dope-sheet rows of `sequence`: every keyed track and the x, y, z rows of the vec3 tracks
/// named in `expanded`, plus one row per clip, audio, sub-sequence or video section track
/// (ADR-8640: its sections' starts and ends are selectable marks) and one per event track (its
/// keys, ADR-8628).
#[must_use]
pub fn rows(sequence: &Sequence, expanded: &BTreeSet<String>) -> Vec<Row> {
    let mut out = Vec::new();
    for (i, track) in sequence.tracks.iter().enumerate() {
        let vec3 = matches!(track.keys, Channel::Vec3(_));
        if !track.keys.is_keyed() {
            // Section tracks draw their sections' marks; an event track draws its keys
            // (ADR-8628: event keys box-select, copy, paste and ripple like the other keys).
            if !matches!(
                track.keys,
                Channel::Clip(_)
                    | Channel::Audio(_)
                    | Channel::Sub(_)
                    | Channel::Video(_)
                    | Channel::Event(_)
                    | Channel::Effect(_)
            ) {
                continue;
            }
            out.push(Row {
                track: i,
                component: None,
                label: format!("{} ({})", track.name, track.keys.kind()),
                opens: false,
            });
            continue;
        }
        out.push(Row {
            track: i,
            component: None,
            label: format!("{} ({})", track.name, track.keys.kind()),
            opens: vec3,
        });
        if vec3 && expanded.contains(&track.name) {
            for (c, name) in COMPONENTS.iter().enumerate() {
                out.push(Row {
                    track: i,
                    component: Some(c),
                    label: format!("    {name}"),
                    opens: false,
                });
            }
        }
    }
    out
}

/// The keys of `tracks` whose times are in `[from, to]`: a box selection over those rows.
#[must_use]
pub fn keys_in_box(sequence: &Sequence, tracks: &[usize], from: f32, to: f32) -> Vec<KeyRef> {
    let (lo, hi) = (from.min(to), from.max(to));
    let mut out: Vec<KeyRef> = tracks
        .iter()
        .flat_map(|&track| {
            key_times(sequence, track)
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .filter(move |(_, t)| *t >= lo && *t <= hi)
                .map(move |(index, _)| KeyRef { track, index })
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

// ---------------------------------------------------------------- the panel

/// Draws the timeline as a collapsible section of the Sequence Curves tab.
pub fn timeline_section(ui: &mut egui::Ui, panel: &mut SeqCurvePanel, world: &mut World) {
    egui::CollapsingHeader::new(tr!("ed-seq-timeline-timeline", "Timeline"))
        .id_salt("seq_timeline")
        .default_open(true)
        .show(ui, |ui| {
            let mut timeline = world.remove_resource::<SeqTimeline>().unwrap_or_default();
            draw(ui, panel, &mut timeline, world);
            world.insert_resource(timeline);
        });
}

/// Draws the timeline on its own (headless tests and hosts that dock it separately).
pub fn seq_timeline_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world.remove_resource::<SeqCurvePanel>().unwrap_or_default();
    let mut timeline = world.remove_resource::<SeqTimeline>().unwrap_or_default();
    draw(ui, &mut panel, &mut timeline, world);
    world.insert_resource(timeline);
    world.insert_resource(panel);
}

fn keep(timeline: &mut SeqTimeline, result: Result<impl Sized, EditError>) {
    match result {
        Ok(_) => timeline.error = None,
        Err(e) => timeline.error = Some(e.message),
    }
}

/// The item a drag in flight carries: an Outliner entity or a Content Browser asset (any asset:
/// the drop check refuses all but prefabs).
fn dragged_item(ctx: &egui::Context) -> Option<crate::seq_tracks::DroppedItem> {
    use crate::seq_tracks::DroppedItem;
    if let Some(drag) = egui::DragAndDrop::payload::<crate::dnd::EntityDrag>(ctx) {
        return drag.entity().map(DroppedItem::Entity);
    }
    egui::DragAndDrop::payload::<crate::dnd::ContentDrag>(ctx)
        .map(|drag| DroppedItem::Prefab(drag.path.clone()))
}

/// Takes the drag's payload so no other drop target also handles it (egui may run the UI twice
/// in one frame); `true` when there was one.
fn take_dragged(ctx: &egui::Context, item: &crate::seq_tracks::DroppedItem) -> bool {
    match item {
        crate::seq_tracks::DroppedItem::Entity(_) => {
            egui::DragAndDrop::take_payload::<crate::dnd::EntityDrag>(ctx).is_some()
        }
        crate::seq_tracks::DroppedItem::Prefab(_) => {
            egui::DragAndDrop::take_payload::<crate::dnd::ContentDrag>(ctx).is_some()
        }
    }
}

/// The time a drop at screen `x` keys: the time under the pointer (the name column drops at the
/// left edge of the view), never negative, on a frame unless **Snap** is off.
#[must_use]
pub fn drop_time(timeline: &SeqTimeline, left: f32, x: f32, fps: f32) -> f32 {
    snapped(timeline, timeline.view.time(left, x.max(left)).max(0.0), fps).max(0.0)
}

/// The drop target over the rows and the header: while an Outliner entity or a Content Browser
/// prefab is dragged over `area` it outlines the area and draws a line at the drop time (in the
/// error tone, with the reason as a tooltip, when the item cannot bind); a release there binds
/// the item with [`crate::seq_tracks::bind_dropped`], one undo entry.
fn drop_zone(
    ui: &egui::Ui,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
    area: egui::Rect,
    left: f32,
    fps: f32,
) {
    let ctx = ui.ctx().clone();
    let pointer = ctx.pointer_hover_pos().filter(|p| area.contains(*p));
    let (Some(item), Some(pointer)) = (dragged_item(&ctx), pointer) else {
        timeline.drop_hover = None;
        return;
    };
    let time = drop_time(timeline, left, pointer.x, fps);
    let refusal = crate::seq_tracks::check_drop(world, &item)
        .err()
        .map(|e| e.message);
    let stroke = match refusal {
        None => ui.visuals().selection.stroke,
        Some(_) => egui::Stroke::new(
            1.5,
            crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, egui::Color32::LIGHT_RED),
        ),
    };
    let painter = ui.painter_at(area);
    painter.rect_stroke(area, 0.0, stroke, egui::StrokeKind::Inside);
    let x = timeline.view.x(left, time);
    painter.line_segment([egui::pos2(x, area.top()), egui::pos2(x, area.bottom())], stroke);
    if let Some(message) = &refusal {
        egui::Tooltip::always_open(
            ctx.clone(),
            ui.layer_id(),
            ui.id().with("seq-drop-refusal"),
            egui::PopupAnchor::Pointer,
        )
        .show(|ui| {
            ui.label(message);
        });
    }
    timeline.drop_hover = Some((time, refusal));
    if ui.input(|i| i.pointer.primary_released()) && take_dragged(&ctx, &item) {
        let result = crate::seq_tracks::bind_dropped(world, panel, item, time);
        if result.is_ok() {
            timeline.selection.clear();
        }
        keep(timeline, result);
        timeline.drop_hover = None;
        ctx.request_repaint();
    }
}

fn draw(ui: &mut egui::Ui, panel: &mut SeqCurvePanel, timeline: &mut SeqTimeline, world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "seq_timeline").entered();
    // The panel drives the clock while playing (the edit world runs no sequencer schedule).
    let dt = ui.input(|i| i.stable_dt).min(0.1);
    if timeline.transport.playing {
        tick(world, panel, timeline, dt);
        ui.ctx().request_repaint();
    }
    let Some((player, playhead, sequence, duration)) = player_state(world, panel) else {
        ui.label(tr!(
            "ed-seq-timeline-no-sequence-player-open-or",
            "No sequence player: open or create a sequence above."
        ));
        return;
    };
    let fps = fps_of(&sequence);
    toolbar(ui, panel, timeline, world, playhead, fps);
    marker_fields(ui, panel, timeline, world);
    let host = cut_host(world, panel);
    let shots = host.and_then(|h| shots_of(world, h));
    timeline.selection.retain(|m| mark_time(&sequence, *m).is_some());
    // The filter narrows the rows only; hidden tracks keep their keys and selection.
    let selected_tracks = if timeline.filter.selected_only {
        filter::selected_tracks(world, player, &timeline.selection)
    } else {
        filter::SelectedTracks::default()
    };
    let visible = visible_tracks(&sequence, &timeline.filter, &selected_tracks);
    let all_rows = rows(&sequence, &timeline.expanded);
    let total = all_rows.iter().filter(|r| r.component.is_none()).count();
    let rows: Vec<Row> = all_rows
        .into_iter()
        .filter(|r| visible.get(r.track).copied().unwrap_or(true))
        .collect();
    let order: Vec<usize> = rows
        .iter()
        .filter(|r| r.component.is_none())
        .map(|r| r.track)
        .collect();

    let text_height = ui
        .text_style_height(&egui::TextStyle::Body)
        .max(ui.text_style_height(&egui::TextStyle::Button));
    let row_height = ROW_HEIGHT
        .max(ui.spacing().interact_size.y)
        .max(text_height + ui.spacing().button_padding.y * 2.0);
    let row_stride = row_height + ui.spacing().item_spacing.y;
    let name_gap = ui
        .spacing()
        .item_spacing
        .x
        .max(ui.ctx().pixels_per_point().recip());
    let min_rows_height = (row_height * 4.0).min(600.0);
    let solo = crate::seq_tracks::soloed(world, player);
    let mut track_actions = Vec::new();
    let width = ui.available_width().max(NAME_WIDTH + 50.0);
    let thumbs_on = shot_thumbs::thumbs_enabled(world);
    let thumb_size = shot_thumbs::thumb_size(world);
    let cut_height = shot_thumbs::cut_row_height(thumbs_on, thumb_size, shots.is_some());
    let header_height = RULER_HEIGHT + MARKER_ROW + cut_height;
    let (header, header_response) =
        ui.allocate_exact_size(egui::vec2(width, header_height), egui::Sense::click_and_drag());
    crate::canvas_keys::name_canvas(
        ui.ctx(),
        header_response.id,
        "Timeline ruler, markers and cuts. Click or drag to scrub; the marks list below edits keys",
    );
    let left = header.left() + NAME_WIDTH;
    let key_width = header.right() - left;
    // Follow the playhead while playing.
    if timeline.transport.playing && timeline.transport.follow {
        let visible = key_width / timeline.view.pixels_per_second;
        if playhead < timeline.view.start || playhead > timeline.view.start + visible {
            timeline.view.start = playhead - visible * 0.1;
        }
    }
    let asked = view_scroll::take_request(world, ScrollView::SequenceTimeline);
    if let Some(x) = asked.x {
        timeline.view.start = x / timeline.view.pixels_per_second;
    }
    zoom_and_pan(ui, timeline, header.union(ui.max_rect()), left);
    let painter = ui.painter_at(header);
    let ruler = egui::Rect::from_min_size(header.min, egui::vec2(width, RULER_HEIGHT));
    let marker_rect = egui::Rect::from_min_size(
        egui::pos2(header.left(), ruler.bottom()),
        egui::vec2(width, MARKER_ROW),
    );
    let cut_rect = egui::Rect::from_min_size(
        egui::pos2(header.left(), marker_rect.bottom()),
        egui::vec2(width, cut_height),
    );
    draw_ruler(
        &painter,
        ruler,
        left,
        &timeline.view,
        fps,
        timeline.transport.range,
    );
    // The sequence's end handle (drag: crop or extend; Alt+drag: stretch).
    let end_x = timeline.view.x(left, sequence.duration() as f32);
    if end_x >= left {
        painter.rect_filled(
            egui::Rect::from_x_y_ranges(end_x - 3.0..=end_x + 3.0, ruler.y_range()),
            1.0,
            crate::theme::ui_tokens(ui.ctx()).accents.select,
        );
    }
    painter.text(
        egui::pos2(marker_rect.left() + 4.0, marker_rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Markers",
        egui::FontId::proportional(12.0),
        ui.visuals().text_color(),
    );
    painter.text(
        egui::pos2(cut_rect.left() + 4.0, cut_rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Cuts",
        egui::FontId::proportional(12.0),
        ui.visuals().text_color(),
    );
    draw_markers(&painter, marker_rect, left, timeline, &sequence);
    if let Some(shots) = &shots {
        draw_cuts(
            &CutDrawArgs {
                ctx: ui.ctx(),
                painter: &painter,
                rect: cut_rect,
                left,
                shots,
                sequence: &sequence,
                thumbs_on,
                thumb_size,
            },
            timeline,
        );
    }
    timeline.cut_row = Some((cut_rect, left));
    timeline.screen_rects = Some(TimelineScreenRects {
        ruler,
        markers: marker_rect,
        cuts: cut_rect,
        left,
    });
    let layout = Header {
        ruler,
        markers: marker_rect,
        cuts: cut_rect,
        left,
        sequence: &sequence,
        shots: shots.as_ref(),
    };
    header_gesture(ui, &header_response, panel, timeline, world, &layout);
    if let Some(shots_ref) = &shots {
        shot_thumb_context_menu(
            &CutMenuArgs {
                response: &header_response,
                cut_rect,
                left,
                playhead,
                shots: shots_ref,
                sequence: &sequence,
            },
            timeline,
            world,
        );
    }
    // The filter sits in the ruler's corner above the track names (no extra row), drawn after
    // the ruler so it paints over the ruler's fill and takes the pointer before the header.
    let corner = egui::Rect::from_min_max(header.min, egui::pos2(left - name_gap, ruler.bottom()));
    if filter::filter_bar(ui, corner, &mut timeline.filter, order.len(), total) {
        ui.ctx().request_repaint();
    }

    // The key rows, virtualized: only rows in view are laid out and painted.
    let mut hits: Vec<(MarkRef, egui::Pos2)> = Vec::new();
    let mut drawn = 0;
    let mut toggled: Option<String> = None;
    let mut row_responses: Vec<egui::Response> = Vec::new();
    let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();
    let focus_id = egui::Id::new(("seq_timeline_track_focus", player));
    let focus_track = ui.data(|d| d.get_temp::<usize>(focus_id));
    let mut scroll = egui::ScrollArea::vertical();
    if let Some(track) = focus_track
        && let Some(row) = rows
            .iter()
            .position(|row| row.track == track && row.component.is_none())
    {
        scroll = scroll.vertical_scroll_offset(row as f32 * row_stride);
    }
    if let Some(y) = asked.y {
        scroll = scroll.vertical_scroll_offset(y);
    }
    let row_area = scroll
        .id_salt("seq_timeline_rows")
        .max_height(ui.available_height().clamp(min_rows_height, 600.0))
        .auto_shrink([false, true])
        .scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Never,
            ..Default::default()
        })
        .show_rows(ui, row_height, rows.len(), |ui, range| {
            for row in &rows[range] {
                drawn += 1;
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(width, row_height), egui::Sense::click_and_drag());
                crate::canvas_keys::name_canvas(
                    ui.ctx(),
                    response.id,
                    &format!("{} dope sheet row", row.label.trim()),
                );
                let painter = ui.painter_at(rect);
                if row.track.is_multiple_of(2) {
                    painter.rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
                }
                let name_rect = egui::Rect::from_min_max(rect.min, egui::pos2(left - name_gap, rect.max.y));
                let track = &sequence.tracks[row.track];
                if row.component.is_none() {
                    let label = crate::seq_tracks::track_row_name(track, solo.contains(&track.name));
                    let caption = if row.opens {
                        format!(
                            "{} {label}",
                            if timeline.expanded.contains(&track.name) {
                                "▾"
                            } else {
                                "▸"
                            }
                        )
                    } else {
                        label.clone()
                    };
                    let name = ui
                        .scope_builder(
                            egui::UiBuilder::new().id(egui::Id::new((
                                "seq_timeline_track",
                                player,
                                row.track,
                            ))),
                            |ui| {
                                ui.put(
                                    name_rect,
                                    egui::Button::selectable(panel.track == row.track, caption).truncate(),
                                )
                            },
                        )
                        .inner;
                    let name =
                        crate::a11y_audit::name(name, egui::WidgetType::Button, &label).on_hover_text(tr!(
                            "ed-seq-timeline-track-name-help",
                            "Up/Down or Home/End moves between tracks. Shift+F10 opens commands"
                        ));
                    if focus_track == Some(row.track) {
                        name.request_focus();
                        ui.data_mut(|d| d.remove::<usize>(focus_id));
                        track_actions.push(crate::seq_tracks::TrackRowAction::Select(row.track));
                    }
                    if name.has_focus() {
                        // Moves between the tracks the filter shows.
                        let at = order.iter().position(|t| *t == row.track).unwrap_or(0);
                        let target = ui.input_mut(|input| {
                            if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                                order.get(at + 1).or(order.last()).copied()
                            } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                                order.get(at.saturating_sub(1)).copied()
                            } else if input.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
                                order.first().copied()
                            } else if input.consume_key(egui::Modifiers::NONE, egui::Key::End) {
                                order.last().copied()
                            } else {
                                None
                            }
                        });
                        if let Some(target) = target {
                            ui.data_mut(|d| d.insert_temp(focus_id, target));
                            ui.ctx().request_repaint();
                        }
                    }
                    if name.clicked() {
                        track_actions.push(crate::seq_tracks::TrackRowAction::Select(row.track));
                        if row.opens {
                            toggled = Some(track.name.clone());
                        }
                    }
                    track_actions.extend(crate::seq_tracks::track_menu(
                        &name,
                        player,
                        row.track,
                        track,
                        solo.contains(&track.name),
                        sequence.tracks.len(),
                    ));
                } else {
                    painter.text(
                        name_rect.left_center() + egui::vec2(ui.spacing().item_spacing.x, 0.0),
                        egui::Align2::LEFT_CENTER,
                        &row.label,
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().text_color(),
                    );
                }
                if row.component.is_none() && path_lane::is_path_track(track) {
                    let key_rect = egui::Rect::from_min_max(egui::pos2(left, rect.top()), rect.max);
                    let cfg = world
                        .get_resource::<path_lane::SeqPathAuthoring>()
                        .map(|a| a.lane_or_default(player, &track.name))
                        .unwrap_or_else(|| path_lane::PathLaneConfig::for_track(&track.name));
                    let top_speed = path_lane::loaded_top_speed(world, &cfg.asset.database);
                    path_lane::draw_lane_overlay(
                        &painter.with_clip_rect(key_rect),
                        key_rect,
                        left,
                        &timeline.view,
                        track,
                        &cfg,
                        top_speed,
                    );
                }
                if row.component.is_none() && matches!(track.keys, Channel::Audio(_)) {
                    let key_rect = egui::Rect::from_min_max(egui::pos2(left, rect.top()), rect.max);
                    waveform::draw_track(
                        &painter.with_clip_rect(key_rect),
                        key_rect,
                        left,
                        &timeline.view,
                        track,
                        &mut timeline.waveforms,
                        ui.visuals().weak_text_color().gamma_multiply(0.7),
                    );
                }
                let times = key_times(&sequence, row.track).unwrap_or_default();
                let visible_end = timeline.view.time(left, rect.right());
                for (index, time) in times.iter().enumerate() {
                    if *time < timeline.view.start - 1.0 || *time > visible_end + 1.0 {
                        continue;
                    }
                    let key = KeyRef {
                        track: row.track,
                        index,
                    };
                    let center = egui::pos2(timeline.view.x(left, *time), rect.center().y);
                    if center.x < left {
                        continue;
                    }
                    let selected = timeline.selection.contains(&MarkRef::Key(key));
                    diamond(&painter, center, selected, row.component.is_some());
                    if timeline.marks_focus == Some(MarkRef::Key(key)) {
                        crate::canvas_keys::focus_ring(
                            &painter,
                            egui::Rect::from_center_size(center, egui::Vec2::splat(KEY_RADIUS * 2.0)),
                        );
                    }
                    hits.push((MarkRef::Key(key), center));
                }
                // A section track's row draws its sections' starts and ends as selectable marks.
                if let Some(spans) =
                    regia_framework::sequencer::sections::section_spans(&sequence.tracks[row.track].keys)
                {
                    let is_effect = matches!(sequence.tracks[row.track].keys, Channel::Effect(_));
                    let capped_map = if is_effect {
                        effects::capped_sections(world, player)
                    } else {
                        std::collections::BTreeMap::new()
                    };
                    for span in &spans {
                        if is_effect {
                            let a = timeline.view.x(left, span.start).max(left);
                            let b = timeline.view.x(left, span.end).min(rect.right());
                            if b > a {
                                let tokens = crate::theme::ui_tokens(ui.ctx());
                                let bar = egui::Rect::from_x_y_ranges(
                                    a..=b,
                                    rect.shrink2(egui::vec2(0.0, 2.0)).y_range(),
                                );
                                let capped =
                                    capped_map.get(&(row.track, span.index)).copied().unwrap_or(false);
                                let fill = if capped {
                                    tokens.warn.gamma_multiply(0.35)
                                } else {
                                    tokens.accents.active.gamma_multiply(0.28)
                                };
                                painter.rect_filled(bar, 2.0, fill);
                                if capped {
                                    painter.rect_stroke(
                                        bar,
                                        2.0,
                                        egui::Stroke::new(1.0, tokens.warn),
                                        egui::StrokeKind::Inside,
                                    );
                                    let badge = tr!("ed-seq-timeline-effect-capped", "Cap");
                                    painter.text(
                                        bar.right_center() - egui::vec2(4.0, 0.0),
                                        egui::Align2::RIGHT_CENTER,
                                        badge,
                                        egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
                                        tokens.warn,
                                    );
                                }
                            }
                        }
                        for (time, end) in [(span.start, false), (span.end, true)] {
                            if time < timeline.view.start - 1.0 || time > visible_end + 1.0 {
                                continue;
                            }
                            let center = egui::pos2(timeline.view.x(left, time), rect.center().y);
                            if center.x < left {
                                continue;
                            }
                            let mark = MarkRef::SectionEnd {
                                track: row.track,
                                index: span.index,
                                end,
                            };
                            let selected = timeline.selection.contains(&mark);
                            section_mark(&painter, center, selected);
                            if timeline.marks_focus == Some(mark) {
                                crate::canvas_keys::focus_ring(
                                    &painter,
                                    egui::Rect::from_center_size(center, egui::Vec2::splat(KEY_RADIUS * 2.0)),
                                );
                            }
                            hits.push((mark, center));
                        }
                    }
                }
                row_rects.push((row.track, rect));
                row_responses.push(response);
            }
        });
    timeline.rows_drawn = drawn;
    timeline.key_points.clone_from(&hits);
    // Time scrolls as points at the present zoom; a view already past the end stays reachable.
    let time_x = timeline.view.start * timeline.view.pixels_per_second;
    let end_x = sequence.duration() as f32 * timeline.view.pixels_per_second;
    view_scroll::record(
        world,
        ScrollView::SequenceTimeline,
        egui::vec2(time_x, row_area.state.offset.y),
        egui::vec2(
            (end_x - key_width).max(time_x),
            row_area.content_size.y - row_area.inner_rect.height(),
        ),
    );
    // After the rows: take a finished waveform or start the next queued sound on the worker, and
    // look again shortly while one is still decoding (the frame after it lands draws it).
    if timeline.waveforms.decode_next(world) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(30));
    }
    if let Some(name) = toggled
        && !timeline.expanded.remove(&name)
    {
        timeline.expanded.insert(name);
    }
    // Playhead and range over everything drawn.
    let all = egui::Rect::from_min_max(
        egui::pos2(left, header.top()),
        egui::pos2(header.right(), ui.min_rect().bottom()),
    );
    let painter = ui.painter_at(all);
    let x = timeline.view.x(left, playhead);
    painter.line_segment(
        [egui::pos2(x, all.top()), egui::pos2(x, all.bottom())],
        egui::Stroke::new(1.5, egui::Color32::from_rgb(230, 80, 60)),
    );
    if let Some(Drag::Box { from, to, .. }) = &timeline.drag {
        painter.rect_stroke(
            egui::Rect::from_two_pos(*from, *to),
            0.0,
            egui::Stroke::new(1.0, ui.visuals().selection.stroke.color),
            egui::StrokeKind::Inside,
        );
    }
    drop_zone(ui, panel, timeline, world, all.union(header), left, fps);
    let frame = KeyFrame {
        hits: &hits,
        rows: &row_rects,
        left,
        playhead,
        fps,
    };
    for response in &row_responses {
        key_gesture(ui, response, panel, timeline, world, &frame);
    }
    let hovered = ui.rect_contains_pointer(all.union(header));
    keyboard(ui, panel, timeline, world, hovered, playhead);
    exact_time_properties(ui, world, panel, timeline, &sequence, fps);
    draw_marks_list(ui, panel, timeline, world, &sequence, &rows, fps);
    path_lane::draw_section(ui, panel, timeline, world, player, &sequence, playhead);
    ui.label(tr!(
        "ed-seq-timeline-key-s-selected",
        "{ $n } / { $n2 }   { $len ->\n    [one] { $len } key\n   *[other] { $len } keys\n} selected{ $n3 }",
        n = show_time(playhead, fps, timeline.transport.display),
        n2 = show_time(duration, fps, timeline.transport.display),
        len = timeline.selection.len(),
        n3 = timeline
            .clipboard
            .as_ref()
            .map_or(String::new(), |c| format!(", {} on the clipboard", c.len()))
    ));
    if let Some(error) = &timeline.error {
        let kib_status_color_1 =
            crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, egui::Color32::LIGHT_RED);
        ui.colored_label(
            kib_status_color_1,
            crate::controls::status_line(crate::theme::Tone::Error, error),
        );
    }
    for action in track_actions {
        use crate::seq_tracks::TrackRowAction;
        if let TrackRowAction::SelectKeys(index) = action {
            timeline.selection = marks_in_box(&sequence, &[index], 0.0, f32::MAX);
            panel.track = index;
            panel.selected = None;
            continue;
        }
        let structural = matches!(
            action,
            TrackRowAction::Delete(_)
                | TrackRowAction::MoveUp(_)
                | TrackRowAction::MoveDown(_)
                | TrackRowAction::Duplicate(_)
        );
        let result = crate::seq_tracks::run_track_row_action(world, panel, action);
        if structural && result.is_ok() {
            timeline.selection.clear();
        }
        keep(timeline, result);
        ui.ctx().request_repaint();
    }
}

/// The name of mark `mark` in the keyboard list: its track, what it is and its time.
fn mark_row_name(sequence: &Sequence, mark: MarkRef) -> String {
    let time = mark_time(sequence, mark).unwrap_or_default();
    match mark {
        MarkRef::Key(key) => {
            let track = sequence.tracks.get(key.track).map_or("", |t| t.name.as_str());
            tr!(
                "ed-seq-timeline-key-row",
                "{ $track } timeline key { $index } at { $time } s",
                track = track,
                index = key.index,
                time = format!("{time:.3}")
            )
        }
        MarkRef::SectionEnd { track, index, end } => {
            let name = sequence.tracks.get(track).map_or("", |t| t.name.as_str());
            let label = sequence
                .tracks
                .get(track)
                .and_then(|t| regia_framework::sequencer::sections::section_spans(&t.keys))
                .and_then(|spans| spans.get(index).map(|s| s.label.clone()))
                .unwrap_or_default();
            format!(
                "{name} section {index} {} at {time:.3} s, {label}",
                if end { "end" } else { "start" }
            )
        }
    }
}

/// Every mark of the dope sheet's rows, in row order (a vec3 track's x, y and z rows show the same
/// keys, so its own row lists them once).
#[must_use]
pub fn mark_list(sequence: &Sequence, rows: &[Row]) -> Vec<MarkRef> {
    let mut out = Vec::new();
    for row in rows.iter().filter(|r| r.component.is_none()) {
        let Some(track) = sequence.tracks.get(row.track) else {
            continue;
        };
        for index in 0..key_times(sequence, row.track).unwrap_or_default().len() {
            out.push(MarkRef::Key(KeyRef {
                track: row.track,
                index,
            }));
        }
        if let Some(spans) = regia_framework::sequencer::sections::section_spans(&track.keys) {
            for span in spans {
                for end in [false, true] {
                    out.push(MarkRef::SectionEnd {
                        track: row.track,
                        index: span.index,
                        end,
                    });
                }
            }
        }
    }
    out
}

/// The keyboard list of the dope sheet's marks (KI-AU-012, the `canvas_keys` convention): one
/// focusable row per key and section end, Up / Down move between them, Enter selects the mark,
/// Left / Right move it by one frame (Shift: ten frames; one undo entry per press, the
/// `editor.seq_keys` path) and Delete removes a key (a section is removed in the section strip).
fn draw_marks_list(
    ui: &mut egui::Ui,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
    sequence: &Sequence,
    rows: &[Row],
    fps: f32,
) {
    use crate::canvas_keys::{RowKey, list_rows};
    let marks = mark_list(sequence, rows);
    ui.strong(tr!(
        "ed-seq-timeline-marks",
        "Marks ({ $len })",
        len = marks.len()
    ));
    ui.weak(tr!(
        "ed-seq-timeline-enter-selects-left-right-one",
        "Enter selects · Left / Right: one frame (Shift: ten) · Delete removes a key"
    ));
    if let [only] = timeline.selection.as_slice() {
        timeline.marks_list.retarget(marks.iter().position(|m| m == only));
    }
    let selected = match timeline.selection.as_slice() {
        [only] => marks.iter().position(|m| m == only),
        _ => None,
    };
    let name = |i: usize| {
        marks
            .get(i)
            .map(|m| mark_row_name(sequence, *m))
            .unwrap_or_default()
    };
    let events = list_rows(
        ui,
        "seq-timeline-marks",
        &mut timeline.marks_list,
        marks.len(),
        crate::canvas_keys::LIST_HEIGHT / 2.0,
        selected,
        &name,
    );
    for event in events {
        match event {
            RowKey::Activate(i) => {
                if let Some(mark) = marks.get(i) {
                    timeline.selection = vec![*mark];
                }
            }
            RowKey::Delete(i) => match marks.get(i) {
                Some(MarkRef::Key(key)) => {
                    let r = edit_keys(world, panel, timeline, &KeyBatch::Delete { keys: vec![*key] });
                    keep(timeline, r);
                }
                Some(MarkRef::SectionEnd { .. }) => {
                    timeline.error =
                        Some("A section is removed in the section strip, not from the marks list".into());
                }
                None => {}
            },
            RowKey::Arrow {
                row,
                dx,
                alt: false,
                coarse,
                ..
            } if dx != 0 => {
                if let Some(mark) = marks.get(row) {
                    let step = crate::seq_curve_panel::frame_step(fps) * if coarse { 10.0 } else { 1.0 };
                    let r = edit_marks_move(world, panel, timeline, &[*mark], dx as f32 * step);
                    keep(timeline, r);
                }
            }
            _ => {}
        }
    }
    timeline.marks_focus = timeline.marks_list.focused().and_then(|i| marks.get(i).copied());
}

fn show_time(time: f32, fps: f32, display: TimeDisplay) -> String {
    match display {
        TimeDisplay::Timecode => timecode(time, fps),
        TimeDisplay::Frames => format!("{}", (f64::from(time) * f64::from(fps)).round() as i64),
    }
}

fn diamond(painter: &egui::Painter, center: egui::Pos2, selected: bool, faint: bool) {
    let r = if faint { KEY_RADIUS - 1.5 } else { KEY_RADIUS };
    let fill = if selected {
        egui::Color32::from_rgb(255, 200, 60)
    } else if faint {
        egui::Color32::from_gray(150)
    } else {
        egui::Color32::from_gray(210)
    };
    painter.add(egui::Shape::convex_polygon(
        vec![
            center + egui::vec2(0.0, -r),
            center + egui::vec2(r, 0.0),
            center + egui::vec2(0.0, r),
            center + egui::vec2(-r, 0.0),
        ],
        fill,
        egui::Stroke::new(1.0, egui::Color32::from_gray(40)),
    ));
}

/// A section start or end mark: a rounded square, blue unselected and yellow selected, so it does
/// not read as a key.
fn section_mark(painter: &egui::Painter, center: egui::Pos2, selected: bool) {
    let r = KEY_RADIUS;
    let fill = if selected {
        egui::Color32::from_rgb(255, 200, 60)
    } else {
        egui::Color32::from_rgb(120, 190, 255)
    };
    painter.rect_filled(
        egui::Rect::from_center_size(center, egui::vec2(r * 1.4, r * 1.4)),
        2.0,
        fill,
    );
}

/// A tick spacing in seconds that puts about 80 points between labels.
fn tick_step(pixels_per_second: f32) -> f32 {
    let raw = 80.0 / pixels_per_second;
    let mut step = 0.01;
    for s in [
        0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
    ] {
        step = s;
        if s >= raw {
            break;
        }
    }
    step
}

fn draw_ruler(
    painter: &egui::Painter,
    rect: egui::Rect,
    left: f32,
    view: &TimeView,
    fps: f32,
    range: Option<(f32, f32)>,
) {
    painter.rect_filled(rect, 0.0, egui::Color32::from_gray(35));
    if let Some((a, b)) = range {
        let r = egui::Rect::from_x_y_ranges(
            view.x(left, a).max(left)..=view.x(left, b).max(left),
            rect.y_range(),
        );
        painter.rect_filled(r, 0.0, egui::Color32::from_rgba_unmultiplied(80, 140, 220, 60));
    }
    let step = tick_step(view.pixels_per_second);
    let end = view.time(left, rect.right());
    let mut t = (view.start.max(0.0) / step).floor() * step;
    let mut guard = 0;
    while t <= end && guard < 500 {
        guard += 1;
        let x = view.x(left, t);
        if x >= left {
            painter.line_segment(
                [egui::pos2(x, rect.bottom() - 6.0), egui::pos2(x, rect.bottom())],
                egui::Stroke::new(1.0, egui::Color32::from_gray(150)),
            );
            let label = if step >= 1.0 {
                format!("{t:.0}s")
            } else {
                format!("{t:.2}s")
            };
            painter.text(
                egui::pos2(x + 2.0, rect.top() + 2.0),
                egui::Align2::LEFT_TOP,
                label,
                egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                egui::Color32::from_gray(190),
            );
        }
        t += step;
    }
    // Frame ticks when frames are wide enough to see.
    if view.pixels_per_second / fps >= 6.0 {
        let mut frame = (view.start.max(0.0) * fps).floor();
        let mut guard = 0;
        while frame / fps <= end && guard < 2000 {
            guard += 1;
            let x = view.x(left, frame / fps);
            if x >= left {
                painter.line_segment(
                    [egui::pos2(x, rect.bottom() - 3.0), egui::pos2(x, rect.bottom())],
                    egui::Stroke::new(1.0, egui::Color32::from_gray(90)),
                );
            }
            frame += 1.0;
        }
    }
}

fn draw_markers(
    painter: &egui::Painter,
    rect: egui::Rect,
    left: f32,
    timeline: &SeqTimeline,
    sequence: &Sequence,
) {
    for (i, marker) in sequence.markers.iter().enumerate() {
        let x = timeline.view.x(left, marker.time);
        if x < left || x > rect.right() {
            continue;
        }
        let color = if timeline.marker == Some(i) {
            egui::Color32::from_rgb(255, 200, 60)
        } else {
            egui::Color32::from_rgb(120, 190, 255)
        };
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(x - 5.0, rect.top() + 2.0),
                egui::pos2(x + 5.0, rect.top() + 2.0),
                egui::pos2(x, rect.top() + 10.0),
            ],
            color,
            egui::Stroke::NONE,
        ));
        painter.text(
            egui::pos2(x + 6.0, rect.top() + 2.0),
            egui::Align2::LEFT_TOP,
            &marker.name,
            egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
            color,
        );
    }
}

struct CutDrawArgs<'a> {
    ctx: &'a egui::Context,
    painter: &'a egui::Painter,
    rect: egui::Rect,
    left: f32,
    shots: &'a ShotSequence,
    sequence: &'a Sequence,
    thumbs_on: bool,
    thumb_size: shot_thumbs::ShotThumbSize,
}

fn draw_cuts(args: &CutDrawArgs<'_>, timeline: &mut SeqTimeline) {
    let CutDrawArgs {
        ctx,
        painter,
        rect,
        left,
        shots,
        sequence,
        thumbs_on,
        thumb_size,
    } = *args;
    let tokens = crate::theme::ui_tokens(ctx);
    let inner = rect.shrink2(egui::vec2(0.0, 3.0));
    let fps = if shots.fps.is_finite() && shots.fps > 0.0 {
        shots.fps
    } else {
        30.0
    };
    for (i, shot) in shots.shots.iter().enumerate() {
        let start = shots.shot_start(i) as f32;
        let dur = shot.effective_duration();
        let a = timeline.view.x(left, start).max(left);
        let b = timeline.view.x(left, start + dur).min(rect.right());
        if b <= a {
            continue;
        }
        let bar = egui::Rect::from_x_y_ranges(a..=b, inner.y_range());
        let fill = if timeline.shot == Some(i) {
            tokens.accents.select.gamma_multiply(0.55)
        } else if i.is_multiple_of(2) {
            tokens.well
        } else {
            tokens.panel
        };
        painter.rect_filled(bar, 2.0, fill);
        let status = timeline.shot_thumbs.status_of(
            shot,
            f64::from(start),
            f64::from(start + dur),
            Some(sequence),
            fps,
            thumb_size,
        );
        if thumbs_on && let Some(tex_id) = timeline.shot_thumbs.texture_id(ctx, &shot.name) {
            let thumb_h = bar.height().max(1.0);
            let thumb_w = (thumb_h * 16.0 / 9.0).min(bar.width()).max(1.0);
            let tint = if status == shot_thumbs::ShotThumbStatus::Stale {
                tokens.warn.gamma_multiply(0.55)
            } else {
                egui::Color32::WHITE
            };
            let mut x = bar.left();
            while x < bar.right() {
                let tile_right = (x + thumb_w).min(bar.right());
                let uv_right = ((tile_right - x) / thumb_w).clamp(0.0, 1.0);
                let tile = egui::Rect::from_x_y_ranges(x..=tile_right, bar.y_range());
                painter.image(
                    tex_id,
                    tile,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(uv_right, 1.0)),
                    tint,
                );
                x += thumb_w;
            }
            // Subtle readable scrim for shot title text over thumbnails.
            let scrim = egui::Rect::from_min_max(
                bar.left_top(),
                egui::pos2(bar.right(), (bar.top() + 15.0).min(bar.bottom())),
            );
            painter.rect_filled(scrim, 0.0, tokens.ground.gamma_multiply(0.65));
        }
        if thumbs_on && status == shot_thumbs::ShotThumbStatus::Stale {
            painter.rect_stroke(
                bar,
                2.0,
                egui::Stroke::new(1.5, tokens.warn),
                egui::StrokeKind::Inside,
            );
            let stale_label = tr!("ed-seq-timeline-shot-thumb-stale", "Stale");
            painter.text(
                bar.right_top() + egui::vec2(-4.0, 2.0),
                egui::Align2::RIGHT_TOP,
                stale_label,
                egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
                tokens.warn,
            );
        } else {
            painter.rect_stroke(
                bar,
                2.0,
                egui::Stroke::new(1.0, tokens.line),
                egui::StrokeKind::Inside,
            );
        }
        painter.text(
            bar.left_top() + egui::vec2(4.0, 2.0),
            egui::Align2::LEFT_TOP,
            &shot.name,
            egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
            tokens.strong,
        );
    }
    // The fade curve: opacity of the fade color, bottom (picture) to top (color).
    let samples = ((inner.width() / 4.0) as usize).clamp(16, 512);
    let points: Vec<egui::Pos2> = fade_curve(shots, samples)
        .into_iter()
        .map(|(t, f)| egui::pos2(timeline.view.x(left, t), inner.bottom() - f * inner.height()))
        .filter(|p| p.x >= left && p.x <= rect.right())
        .collect();
    if points.len() >= 2 {
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, tokens.strong)));
    }
}

struct CutMenuArgs<'a> {
    response: &'a egui::Response,
    cut_rect: egui::Rect,
    left: f32,
    playhead: f32,
    shots: &'a ShotSequence,
    sequence: &'a Sequence,
}

fn shot_thumb_context_menu(args: &CutMenuArgs<'_>, timeline: &mut SeqTimeline, world: &mut World) {
    let CutMenuArgs {
        response,
        cut_rect,
        left,
        playhead,
        shots,
        sequence,
    } = *args;
    let hovered_shot = response
        .ctx
        .pointer_latest_pos()
        .filter(|p| cut_rect.contains(*p) && p.x >= left)
        .and_then(|p| {
            let t = timeline.view.time(left, p.x);
            shots.shots.iter().enumerate().find_map(|(i, s)| {
                let a = shots.shot_start(i) as f32;
                let b = a + s.effective_duration();
                (t >= a && t <= b).then_some(i)
            })
        });
    let Some(shot_idx) = hovered_shot.or(timeline.shot).filter(|&i| i < shots.shots.len()) else {
        return;
    };
    response.context_menu(|ui| {
        if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_SHOT_THUMBS_REFRESH_ONE).clicked()
        {
            shot_thumbs::refresh_shot(
                world,
                &mut timeline.shot_thumbs,
                shots,
                shot_idx,
                Some(sequence),
                None,
            );
            ui.close();
        }
        let start = shots.shot_start(shot_idx) as f32;
        let end = start + shots.shots[shot_idx].effective_duration();
        let inside = playhead >= start - 1.0e-5 && playhead <= end + 1.0e-5;
        let fps = if shots.fps.is_finite() && shots.fps > 0.0 {
            shots.fps
        } else {
            30.0
        };
        let local_frame = ((playhead - start).max(0.0) * fps).round() as u64;
        if crate::agent_parity::action_enabled(
            ui,
            inside,
            &crate::agent_parity::SEQ_SHOT_THUMBS_REFRESH_PLAYHEAD,
            None,
        )
        .clicked()
        {
            shot_thumbs::refresh_shot(
                world,
                &mut timeline.shot_thumbs,
                shots,
                shot_idx,
                Some(sequence),
                Some(local_frame),
            );
            ui.close();
        }
        if crate::agent_parity::action_enabled(
            ui,
            inside,
            &crate::agent_parity::SEQ_SHOT_THUMBS_PIN_FRAME,
            None,
        )
        .clicked()
        {
            let entry = timeline
                .shot_thumbs
                .entries
                .entry(shots.shots[shot_idx].name.clone())
                .or_default();
            entry.pinned_frame = Some(local_frame);
            ui.close();
        }
        if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_SHOT_THUMBS_RESET_FRAME).clicked()
        {
            let entry = timeline
                .shot_thumbs
                .entries
                .entry(shots.shots[shot_idx].name.clone())
                .or_default();
            entry.pinned_frame = None;
            ui.close();
        }
        ui.separator();
        if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_SHOT_THUMBS_REFRESH_ALL).clicked()
        {
            shot_thumbs::refresh_all(world, &mut timeline.shot_thumbs, shots, Some(sequence));
            ui.close();
        }
    });
}

fn zoom_and_pan(ui: &egui::Ui, timeline: &mut SeqTimeline, area: egui::Rect, left: f32) {
    if !ui.rect_contains_pointer(area) {
        return;
    }
    let (zoom, scroll, pointer, middle) = ui.input(|i| {
        (
            i.zoom_delta(),
            i.smooth_scroll_delta,
            i.pointer.hover_pos(),
            i.pointer.middle_down(),
        )
    });
    let anchor = pointer.map_or(timeline.view.start, |p| timeline.view.time(left, p.x));
    if (zoom - 1.0).abs() > f32::EPSILON {
        timeline.view.zoom(zoom, anchor);
    }
    // A horizontal wheel (or Shift+wheel) pans.
    if scroll.x.abs() > 0.0 {
        timeline.view.start -= scroll.x / timeline.view.pixels_per_second;
    }
    if middle {
        let delta = ui.input(|i| i.pointer.delta());
        timeline.view.start -= delta.x / timeline.view.pixels_per_second;
        timeline.drag.get_or_insert(Drag::Pan);
    } else if matches!(timeline.drag, Some(Drag::Pan)) {
        timeline.drag = None;
    }
}

fn snapped(timeline: &SeqTimeline, time: f32, fps: f32) -> f32 {
    if timeline.snap {
        snap_to_frame(time, fps)
    } else {
        time
    }
}

/// The header's rows and what they show this frame.
struct Header<'a> {
    ruler: egui::Rect,
    markers: egui::Rect,
    cuts: egui::Rect,
    left: f32,
    sequence: &'a Sequence,
    shots: Option<&'a ShotSequence>,
}

fn header_gesture(
    ui: &egui::Ui,
    response: &egui::Response,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
    layout: &Header<'_>,
) {
    let Header {
        ruler,
        markers,
        cuts,
        left,
        sequence,
        shots,
    } = *layout;
    let fps = fps_of(sequence);
    // Plain wheel over the header zooms.
    let wheel = ui.input(|i| i.smooth_scroll_delta.y);
    if wheel.abs() > 0.0
        && let Some(pos) = response.hover_pos()
    {
        timeline
            .view
            .zoom((wheel / 200.0).exp(), timeline.view.time(left, pos.x));
    }
    let Some(pos) = response.interact_pointer_pos() else {
        return;
    };
    let time = timeline.view.time(left, pos.x).max(0.0);
    if response.drag_started() || response.clicked() {
        // Hit-test where the button went down.
        let pos = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
        let time = timeline.view.time(left, pos.x).max(0.0);
        timeline.drag = None;
        let end_x = timeline.view.x(left, sequence.duration() as f32);
        if ruler.contains(pos) && (end_x - pos.x).abs() <= 5.0 {
            timeline.begin_gesture();
            timeline.drag = Some(Drag::SeqEnd {
                origin: Box::new(sequence.clone()),
            });
        } else if ruler.contains(pos) {
            timeline.drag = Some(Drag::Scrub);
        } else if markers.contains(pos) {
            let hit = sequence
                .markers
                .iter()
                .position(|m| (timeline.view.x(left, m.time) - pos.x).abs() <= 6.0);
            timeline.marker = hit;
            if let Some(i) = hit {
                timeline.begin_gesture();
                timeline.drag = Some(Drag::Marker(i));
            }
        } else if cuts.contains(pos)
            && let Some(shots) = shots
        {
            let boundary = cut_times(shots)
                .iter()
                .position(|t| (timeline.view.x(left, *t) - pos.x).abs() <= 5.0);
            let end = shots.duration() as f32;
            // Capture the press-time shot list and sequence for every cut or trim drag so each
            // drag frame re-applies cleanly from the press point (independent of pointer speed,
            // lossless if dragged inward and back out in one gesture; non-ripple edits still push
            // a plain cut undo entry because `ripple_span` checks `edit.ripple`).
            let origin = Some(capture_cut_base(world, panel));
            if let Some(cut) = boundary {
                timeline.begin_gesture();
                timeline.drag = Some(Drag::Cut { cut, origin });
            } else if (timeline.view.x(left, end) - pos.x).abs() <= 5.0 {
                timeline.begin_gesture();
                timeline.drag = Some(Drag::Trim {
                    shot: shots.shots.len().saturating_sub(1),
                    origin,
                });
            } else {
                timeline.shot = shots.locate(f64::from(time)).map(|(i, _)| i);
            }
        }
    }
    if response.clicked() || response.dragged() {
        match timeline.drag.clone() {
            Some(Drag::Scrub) => {
                if let Some((entity, ..)) = player_state(world, panel) {
                    seek_all(world, entity, snapped(timeline, time, fps));
                }
            }
            Some(Drag::Marker(i)) if response.dragged() => {
                let at = snapped(timeline, time, fps);
                let r = edit_marker(world, panel, timeline, MarkerOp::Move { index: i, time: at });
                keep(timeline, r);
            }
            Some(Drag::SeqEnd { origin }) if response.dragged() => {
                let at = snapped(timeline, time, fps).max(1.0 / fps.max(1.0));
                let stretch = ui.input(|i| i.modifiers.alt);
                let r = edit_sequence_length(world, panel, timeline, Some(&origin), Some(at), stretch);
                keep(timeline, r);
            }
            Some(Drag::Cut { cut, origin }) if response.dragged() => {
                let at = snapped(timeline, time, fps);
                let edit = CutEdit::Move {
                    cut,
                    time: at,
                    ripple: timeline.ripple,
                };
                let r = edit_cuts_from(world, panel, timeline, &edit, origin.as_ref());
                keep(timeline, r);
            }
            Some(Drag::Trim { shot, origin }) if response.dragged() => {
                // The shot's start at the press (a trim never moves its own shot's start).
                let from = origin.as_ref().and_then(|(list, _)| list.as_ref()).or(shots);
                if let Some(list) = from {
                    let start = list.shot_start(shot) as f32;
                    let at = snapped(timeline, time, fps);
                    let edit = CutEdit::Trim {
                        shot,
                        duration: at - start,
                        ripple: timeline.ripple,
                    };
                    let r = edit_cuts_from(world, panel, timeline, &edit, origin.as_ref());
                    keep(timeline, r);
                }
            }
            _ => {}
        }
    }
    if response.drag_stopped() || response.clicked() {
        end_gesture(world, timeline);
    }
}

fn end_gesture(world: &mut World, timeline: &mut SeqTimeline) {
    if timeline.gesture.take().is_some() {
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .seal();
    }
    if !matches!(timeline.drag, Some(Drag::Box { .. })) {
        timeline.drag = None;
    }
}

/// The state a rippling cut or trim drag re-applies to: the cut host's shot list and the panel
/// player's sequence.
fn capture_cut_base(world: &mut World, panel: &SeqCurvePanel) -> CutBase {
    let host = cut_host(world, panel);
    let shots = host.and_then(|h| shots_of(world, h));
    let sequence = player_of(world, panel)
        .and_then(|e| world.get::<SequencePlayer>(e))
        .map(|p| p.sequence().clone())
        .unwrap_or_default();
    (shots, sequence)
}

/// Where the drawn marks (keys, section ends) and rows are this frame.
struct KeyFrame<'a> {
    hits: &'a [(MarkRef, egui::Pos2)],
    rows: &'a [(usize, egui::Rect)],
    left: f32,
    playhead: f32,
    fps: f32,
}

fn key_gesture(
    ui: &egui::Ui,
    response: &egui::Response,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
    frame: &KeyFrame<'_>,
) {
    let KeyFrame {
        hits,
        rows,
        left,
        playhead,
        fps,
    } = *frame;
    let (shift, alt) = ui.input(|i| (i.modifiers.shift, i.modifiers.alt));
    let hit_at = |pos: egui::Pos2| {
        hits.iter()
            .filter(|(_, c)| {
                (c.x - pos.x).abs() <= KEY_RADIUS + 1.0 && (c.y - pos.y).abs() <= KEY_RADIUS + 1.0
            })
            .min_by(|a, b| (a.1.x - pos.x).abs().total_cmp(&(b.1.x - pos.x).abs()))
            .map(|(m, _)| *m)
    };
    if response.clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && pos.x >= left
    {
        match hit_at(pos) {
            Some(mark) if shift => {
                if let Some(i) = timeline.selection.iter().position(|m| *m == mark) {
                    timeline.selection.remove(i);
                } else {
                    timeline.selection.push(mark);
                }
            }
            Some(mark) => timeline.selection = vec![mark],
            None if !shift => timeline.selection.clear(),
            None => {}
        }
        timeline.selection.sort_unstable();
    }
    // A drag starts where the button went down, not where the pointer is when it is decided.
    let origin = ui
        .input(|i| i.pointer.press_origin())
        .or_else(|| response.interact_pointer_pos());
    if response.drag_started()
        && let Some(pos) = origin
        && pos.x >= left
    {
        match hit_at(pos) {
            Some(mark) => {
                if !timeline.selection.contains(&mark) {
                    if !shift {
                        timeline.selection.clear();
                    }
                    timeline.selection.push(mark);
                    timeline.selection.sort_unstable();
                }
                if let Some((_, _, sequence, _)) = player_state(world, panel) {
                    timeline.begin_gesture();
                    timeline.drag = Some(Drag::Keys {
                        origin: sequence,
                        marks: timeline.selection.clone(),
                        start_time: timeline.view.time(left, pos.x),
                        // Alt scales the marks (keys and section ends) about the playhead.
                        scale: alt,
                        pivot: playhead,
                    });
                }
            }
            None => {
                let to = response.interact_pointer_pos().unwrap_or(pos);
                timeline.drag = Some(Drag::Box {
                    from: pos,
                    to,
                    add: shift,
                });
            }
        }
    }
    if response.dragged()
        && let Some(pos) = response.interact_pointer_pos()
    {
        match &mut timeline.drag {
            Some(Drag::Box { to, .. }) => *to = pos,
            Some(Drag::Keys {
                origin,
                marks,
                start_time,
                scale,
                pivot,
            }) => {
                let now = timeline.view.time(left, pos.x);
                // Every frame of the drag edits the drag's starting sequence, so a refused
                // position leaves the last good one and nothing accumulates. The moved marks
                // come back at their new places (a key may re-sort to a new index).
                let moved = if *scale {
                    let from = *start_time - *pivot;
                    if from.abs() < 1e-4 {
                        None
                    } else {
                        let factor = ((now - *pivot) / from).max(0.01);
                        let mut next = origin.clone();
                        let scaled = if timeline.scale_stretch {
                            apply_mark_scale_stretch(&mut next, marks, *pivot, factor)
                        } else {
                            apply_mark_scale(&mut next, marks, *pivot, factor)
                        };
                        scaled.ok().map(|selected| (next, selected))
                    }
                } else {
                    let raw = now - *start_time;
                    let delta = if timeline.snap {
                        snap_to_frame(raw, fps)
                    } else {
                        raw
                    };
                    let mut next = origin.clone();
                    apply_mark_move(&mut next, marks, delta)
                        .ok()
                        .map(|selected| (next, selected))
                };
                if let Some((next, selected)) = moved {
                    let r = edit_sequence(world, panel, timeline, "Move sequence keys", |s| {
                        *s = next.clone();
                        Ok(())
                    });
                    if r.is_ok() {
                        timeline.selection = selected;
                    }
                }
            }
            _ => {}
        }
    }
    if response.drag_stopped() {
        if let Some(Drag::Box { from, to, add }) = timeline.drag.take() {
            let area = egui::Rect::from_two_pos(from, to);
            let mut picked: Vec<MarkRef> = hits
                .iter()
                .filter(|(_, c)| area.contains(*c))
                .map(|(m, _)| *m)
                .collect();
            // Rows of a box that were not drawn keep nothing; a row's own marks decide.
            picked.retain(|m| {
                rows.iter().any(|(t, r)| {
                    *t == match m {
                        MarkRef::Key(k) => k.track,
                        MarkRef::SectionEnd { track, .. } => *track,
                    } && r.intersects(area)
                })
            });
            if add {
                timeline.selection.extend(picked);
            } else {
                timeline.selection = picked;
            }
            timeline.selection.sort_unstable();
            timeline.selection.dedup();
        }
        end_gesture(world, timeline);
    }
}

fn keyboard(
    ui: &egui::Ui,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
    hovered: bool,
    playhead: f32,
) {
    // A focused row of the marks list owns the keys (Delete, Space) while it has the focus.
    if !hovered || ui.ctx().egui_wants_keyboard_input() || timeline.marks_list.row_focused {
        return;
    }
    use egui::Key;
    let pressed: Vec<Key> = ui.input(|i| {
        [
            Key::Space,
            Key::J,
            Key::K,
            Key::L,
            Key::Home,
            Key::End,
            Key::Comma,
            Key::Period,
            Key::Delete,
            Key::Backspace,
        ]
        .into_iter()
        .filter(|k| i.key_pressed(*k))
        .collect()
    });
    let (copy, paste) = ui.input(|i| {
        (
            i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
            i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))),
        )
    });
    for key in pressed {
        let op = match key {
            Key::Space => Some(TransportOp::Toggle),
            Key::J => Some(TransportOp::Reverse),
            Key::K => Some(TransportOp::Pause),
            Key::L => Some(TransportOp::Play),
            Key::Home => Some(TransportOp::Home),
            Key::End => Some(TransportOp::End),
            Key::Comma => Some(TransportOp::Step(-1)),
            Key::Period => Some(TransportOp::Step(1)),
            _ => None,
        };
        if let Some(op) = op {
            let r = transport(world, panel, timeline, op);
            keep(timeline, r);
        } else {
            // Delete removes the selected keys; section ends are not keys and stay selected.
            let keys: Vec<KeyRef> = timeline
                .selection
                .iter()
                .filter_map(|m| match m {
                    MarkRef::Key(k) => Some(*k),
                    MarkRef::SectionEnd { .. } => None,
                })
                .collect();
            if !keys.is_empty() {
                let r = edit_keys(world, panel, timeline, &KeyBatch::Delete { keys });
                if r.is_ok() {
                    timeline.selection.clear();
                }
                keep(timeline, r);
            }
        }
    }
    if copy {
        let r = copy_selection(world, panel, timeline);
        keep(timeline, r);
    }
    if paste {
        let r = paste_at(world, panel, timeline, playhead);
        keep(timeline, r);
    }
}

/// Copies the selected keys and sections to the timeline's clipboard (`copy_marks`: a section with
/// either end selected is copied whole). Returns how many keys and sections. Codes:
/// `seq_keys_empty` (nothing selected) and those of `copy_marks`.
pub fn copy_selection(
    world: &mut World,
    panel: &SeqCurvePanel,
    timeline: &mut SeqTimeline,
) -> Result<usize, EditError> {
    let Some((_, _, sequence, _)) = player_state(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    if timeline.selection.is_empty() {
        return refuse("seq_keys_empty", "no keys selected");
    }
    let clip = copy_marks(&sequence, &timeline.selection)?;
    let n = clip.len();
    timeline.clipboard = Some(clip);
    Ok(n)
}

/// Pastes the clipboard (keys and sections) at `time` into the panel's player (one undo entry);
/// selects the pasted keys and both ends of each pasted section. Code: `seq_keys_empty` (nothing
/// copied) and those of `paste_marks`.
pub fn paste_at(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    time: f32,
) -> Result<Vec<MarkRef>, EditError> {
    let Some(clip) = timeline.clipboard.clone() else {
        return refuse("seq_keys_empty", "nothing copied yet");
    };
    let selected = edit_sequence(world, panel, timeline, "Paste sequence keys", |s| {
        regia_framework::sequencer::edit::timeline::paste_marks(s, &clip, time)
    })?;
    timeline.selection.clone_from(&selected);
    Ok(selected)
}

/// Shows the first selected keyed track in the curve editor below (component x of a vec3).
pub fn open_in_curve_editor(panel: &mut SeqCurvePanel, timeline: &SeqTimeline) -> Result<usize, EditError> {
    let Some(MarkRef::Key(key)) = timeline.selection.iter().find(|m| matches!(m, MarkRef::Key(_))) else {
        return refuse("seq_keys_empty", "select a key of the track to open");
    };
    panel.track = key.track;
    panel.component = 0;
    panel.selected = Some(key.index);
    Ok(key.track)
}

fn toolbar(
    ui: &mut egui::Ui,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
    playhead: f32,
    fps: f32,
) {
    ui.horizontal_wrapped(|ui| {
        if let Some(player) = player_of(world, panel)
            && let Some(time) = exact_time_field(
                ui,
                egui::Id::new(("seq_exact_playhead", player)),
                &tr!("ed-seq-timeline-playhead", "Playhead time"),
                playhead,
                fps,
                timeline.transport.display,
            )
        {
            let result = time.and_then(|time| transport(world, panel, timeline, TransportOp::Seek(time)));
            finish_time_field(
                ui,
                egui::Id::new(("seq_exact_playhead", player)),
                timeline,
                result.map(|_| ()),
            );
        }
        let mut op = None;
        // Transport glyphs from the editor's symbol set, each with a spoken name (ADR-8586).
        if crate::a11y_audit::name(
            ui.button("⏮"),
            egui::WidgetType::Button,
            &tr!("ed-seq-timeline-go-to-start", "Go to start"),
        )
        .on_hover_text(tr!(
            "ed-seq-timeline-home-the-play-range-s",
            "Home: the play range's start"
        ))
        .clicked()
        {
            op = Some(TransportOp::Home);
        }
        if crate::a11y_audit::name(
            ui.button("⏪"),
            egui::WidgetType::Button,
            &tr!("ed-seq-timeline-play-in-reverse", "Play in reverse"),
        )
        .on_hover_text(tr!("ed-seq-timeline-j-play-in-reverse", "J: play in reverse"))
        .clicked()
        {
            op = Some(TransportOp::Reverse);
        }
        let playing = timeline.transport.playing;
        if ui
            .button(if playing { "Pause" } else { "Play" })
            .on_hover_text(tr!("ed-seq-timeline-space", "Space"))
            .clicked()
        {
            op = Some(TransportOp::Toggle);
        }
        if ui.button(tr!("ed-seq-timeline-stop", "Stop")).clicked() {
            op = Some(TransportOp::Stop);
        }
        if crate::a11y_audit::name(
            ui.button("⏭"),
            egui::WidgetType::Button,
            &tr!("ed-seq-timeline-go-to-end", "Go to end"),
        )
        .on_hover_text(tr!(
            "ed-seq-timeline-end-the-play-range-s",
            "End: the play range's end"
        ))
        .clicked()
        {
            op = Some(TransportOp::End);
        }
        let mut looping = timeline.transport.looping;
        if ui
            .checkbox(&mut looping, tr!("ed-seq-timeline-loop", "Loop"))
            .changed()
        {
            op = Some(TransportOp::Loop(looping));
        }
        if ui
            .button(tr!("ed-seq-timeline-in", "In"))
            .on_hover_text(tr!(
                "ed-seq-timeline-set-the-play-range-s",
                "Set the play range's start at the playhead"
            ))
            .clicked()
        {
            let out = timeline.transport.range.map_or(f32::MAX, |r| r.1);
            let end = player_state(world, panel).map_or(out, |(_, _, _, d)| out.min(d));
            op = Some(TransportOp::Range(Some((playhead, end))));
        }
        if ui
            .button(tr!("ed-seq-timeline-out", "Out"))
            .on_hover_text(tr!(
                "ed-seq-timeline-set-the-play-range-s-2",
                "Set the play range's end at the playhead"
            ))
            .clicked()
        {
            let start = timeline.transport.range.map_or(0.0, |r| r.0);
            op = Some(TransportOp::Range(Some((start, playhead))));
        }
        if timeline.transport.range.is_some()
            && ui
                .button(tr!("ed-seq-timeline-clear-range", "Clear range"))
                .clicked()
        {
            op = Some(TransportOp::Range(None));
        }
        let frames = timeline.transport.display == TimeDisplay::Frames;
        if ui
            .selectable_label(frames, if frames { "Frames" } else { "Timecode" })
            .on_hover_text(tr!("ed-seq-timeline-fps", "{ $fps } fps", fps = fps))
            .clicked()
        {
            op = Some(TransportOp::Display(if frames {
                TimeDisplay::Timecode
            } else {
                TimeDisplay::Frames
            }));
        }
        if let Some(op) = op {
            let r = transport(world, panel, timeline, op);
            keep(timeline, r);
        }
        ui.separator();
        ui.checkbox(&mut timeline.snap, tr!("ed-seq-timeline-snap", "Snap"));
        ui.checkbox(&mut timeline.ripple, tr!("ed-seq-timeline-ripple", "Ripple"))
            .on_hover_text(tr!(
                "ed-seq-timeline-cut-moves-and-trims-shift",
                "Cut moves and trims shift later keys, markers and cuts"
            ));
        ui.add_enabled(
            timeline.ripple,
            egui::Checkbox::new(&mut timeline.ripple_drop, tr!("ed-seq-timeline-drop", "Drop")),
        )
        .on_hover_text(tr!(
            "ed-seq-timeline-a-shortening-ripple-drops-the",
            "A shortening ripple drops the keys, markers and sections in the removed span instead of refusing"
        ));
        ui.checkbox(
            &mut timeline.scale_stretch,
            tr!("ed-seq-timeline-stretch", "Stretch"),
        )
        .on_hover_text(tr!(
            "ed-seq-timeline-a-scale-keeps-a-whole",
            "A scale keeps a whole section's content: its speed follows the new length"
        ));
        ui.checkbox(
            &mut timeline.transport.follow,
            tr!("ed-seq-timeline-follow", "Follow"),
        );
        if ui.button(tr!("ed-seq-timeline-copy", "Copy")).clicked() {
            let r = copy_selection(world, panel, timeline);
            keep(timeline, r);
        }
        if ui
            .button(tr!("ed-seq-timeline-paste", "Paste"))
            .on_hover_text(tr!("ed-seq-timeline-at-the-playhead", "At the playhead"))
            .clicked()
        {
            let r = paste_at(world, panel, timeline, playhead);
            keep(timeline, r);
        }
        if ui
            .button(tr!("ed-seq-timeline-delete-keys", "Delete keys"))
            .clicked()
        {
            let keys: Vec<KeyRef> = timeline
                .selection
                .iter()
                .filter_map(|m| match m {
                    MarkRef::Key(k) => Some(*k),
                    MarkRef::SectionEnd { .. } => None,
                })
                .collect();
            let r = edit_keys(world, panel, timeline, &KeyBatch::Delete { keys });
            if r.is_ok() {
                timeline.selection.clear();
            }
            keep(timeline, r);
        }
        if ui
            .button(tr!(
                "ed-seq-timeline-open-in-curve-editor",
                "Open in curve editor"
            ))
            .clicked()
        {
            let r = open_in_curve_editor(panel, timeline);
            keep(timeline, r);
        }
        ui.separator();
        let mut thumbs_on = shot_thumbs::thumbs_enabled(world);
        if crate::agent_parity::action_toggle(
            ui,
            &crate::agent_parity::SEQ_SHOT_THUMBS_TOGGLE,
            &mut thumbs_on,
        )
        .changed()
        {
            let mut prefs =
                world.get_resource_or_insert_with(crate::editor_prefs::EditorPreferences::default);
            let _ = prefs.set(
                shot_thumbs::SHOT_THUMBS_PREF,
                &crate::editor_prefs::PrefValue::Bool(thumbs_on),
            );
        }
        if thumbs_on {
            let current_size = shot_thumbs::thumb_size(world);
            for (size, action) in [
                (
                    shot_thumbs::ShotThumbSize::Small,
                    &crate::agent_parity::SEQ_SHOT_THUMBS_SIZE_SMALL,
                ),
                (
                    shot_thumbs::ShotThumbSize::Medium,
                    &crate::agent_parity::SEQ_SHOT_THUMBS_SIZE_MEDIUM,
                ),
                (
                    shot_thumbs::ShotThumbSize::Large,
                    &crate::agent_parity::SEQ_SHOT_THUMBS_SIZE_LARGE,
                ),
            ] {
                let label = action.label_text();
                if crate::agent_parity::action_selectable(ui, action, &label, current_size == size).clicked()
                {
                    let mut prefs =
                        world.get_resource_or_insert_with(crate::editor_prefs::EditorPreferences::default);
                    let _ = prefs.set(
                        shot_thumbs::SHOT_THUMB_SIZE_PREF,
                        &crate::editor_prefs::PrefValue::Text(size.name().to_string()),
                    );
                }
            }
        }
        let host = cut_host(world, panel);
        let shots = host.and_then(|h| shots_of(world, h));
        if crate::agent_parity::action_enabled(
            ui,
            shots.is_some(),
            &crate::agent_parity::SEQ_SHOT_THUMBS_REFRESH_ALL,
            None,
        )
        .clicked()
            && let Some(shots) = &shots
        {
            let seq = player_state(world, panel).map(|(_, _, s, _)| s);
            shot_thumbs::refresh_all(world, &mut timeline.shot_thumbs, shots, seq.as_ref());
        }
    });
}

/// A text field over `current`, drawn by `add`. What is typed is kept under `id` while the field has
/// the focus; `true` on the frame the field is left (Enter or a click elsewhere) with another text.
/// Escape drops the edit. Returns the text the field shows.
fn draft_text(
    ui: &mut egui::Ui,
    id: egui::Id,
    current: &str,
    add: impl FnOnce(&mut egui::Ui, &mut String) -> egui::Response,
) -> (String, bool) {
    let mut text = ui
        .data(|d| d.get_temp::<String>(id))
        .unwrap_or_else(|| current.to_string());
    let response = add(ui, &mut text);
    if response.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, text.clone()));
        return (text, false);
    }
    ui.data_mut(|d| d.remove::<String>(id));
    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return (current.to_string(), false);
    }
    let done = response.lost_focus() && text != current;
    (text, done)
}

fn marker_fields(
    ui: &mut egui::Ui,
    panel: &mut SeqCurvePanel,
    timeline: &mut SeqTimeline,
    world: &mut World,
) {
    let Some((player, playhead, sequence, _)) = player_state(world, panel) else {
        return;
    };
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(tr!("ed-seq-timeline-add-marker", "Add marker"))
            .on_hover_text(tr!("ed-seq-timeline-at-the-playhead", "At the playhead"))
            .clicked()
        {
            let r = edit_marker(
                world,
                panel,
                timeline,
                MarkerOp::Add {
                    name: None,
                    time: playhead,
                    payload: String::new(),
                },
            );
            if let Ok(i) = &r {
                timeline.marker = Some(*i);
            }
            keep(timeline, r);
        }
        if let Some(i) = timeline.marker.filter(|i| *i < sequence.markers.len()) {
            let marker = &sequence.markers[i];
            // Accessible names for the marker and CSV fields (ADR-7383's panel audit).
            let id = egui::Id::new(("seq_marker_name", player, i));
            let (name, done) = draft_text(ui, id, &marker.name, |ui, name| {
                crate::a11y_audit::name(
                    ui.add(crate::controls::floor_singleline(ui, name).desired_width(100.0)),
                    egui::WidgetType::TextEdit,
                    &tr!("ed-seq-timeline-marker-name", "Marker name"),
                )
            });
            if done {
                let r = edit_marker(world, panel, timeline, MarkerOp::Rename { index: i, name });
                keep(timeline, r);
            }
            let id = egui::Id::new(("seq_marker_payload", player, i));
            let (payload, done) = draft_text(ui, id, &marker.payload, |ui, payload| {
                crate::a11y_audit::name(
                    ui.add(
                        crate::controls::floor_singleline(ui, payload)
                            .hint_text(tr!("ed-seq-timeline-payload", "payload"))
                            .desired_width(140.0),
                    ),
                    egui::WidgetType::TextEdit,
                    &tr!("ed-seq-timeline-marker-payload", "Marker payload"),
                )
            });
            if done {
                let r = edit_marker(world, panel, timeline, MarkerOp::Payload { index: i, payload });
                keep(timeline, r);
            }
            if ui
                .button(tr!("ed-seq-timeline-delete-marker", "Delete marker"))
                .clicked()
            {
                let r = edit_marker(world, panel, timeline, MarkerOp::Delete { index: i });
                timeline.marker = None;
                keep(timeline, r);
            }
        }
        crate::a11y_audit::name(
            ui.add(
                crate::controls::floor_singleline(ui, &mut timeline.csv_path)
                    .hint_text(tr!("ed-seq-timeline-markers-csv", "markers .csv"))
                    .desired_width(120.0),
            ),
            egui::WidgetType::TextEdit,
            &tr!("ed-seq-timeline-markers-csv-path", "Markers CSV path"),
        );
        let path = timeline.csv_path.trim().to_string();
        if ui
            .button(tr!("ed-seq-timeline-import-csv", "Import CSV"))
            .clicked()
        {
            let r = read_marker_csv(world, &path)
                .and_then(|csv| edit_marker(world, panel, timeline, MarkerOp::ImportCsv { csv }));
            keep(timeline, r);
        }
        if ui
            .button(tr!("ed-seq-timeline-export-csv", "Export CSV"))
            .clicked()
        {
            let r = export_markers_to(world, panel, &path);
            keep(timeline, r);
        }
        ui.separator();
        if ui
            .button(tr!("ed-seq-timeline-add-cut", "Add cut"))
            .on_hover_text(tr!(
                "ed-seq-timeline-at-the-playhead-from-the",
                "At the playhead, from the selected or active camera"
            ))
            .clicked()
        {
            let r = camera_pose(world, None).and_then(|pose| {
                edit_cuts(
                    world,
                    panel,
                    timeline,
                    &CutEdit::Add {
                        time: playhead,
                        pose,
                        ripple: timeline.ripple,
                    },
                )
            });
            keep(timeline, r);
        }
        let host = cut_host(world, panel);
        let shots = host.and_then(|h| shots_of(world, h));
        let picked = shots
            .as_ref()
            .zip(timeline.shot)
            .filter(|(s, i)| *i < s.shots.len());
        if let Some((shots, i)) = picked {
            let shot = &shots.shots[i];
            ui.label(format!("{}:", shot.name));
            let (mut fade_in, mut fade_out) = (shot.fade_in, shot.fade_out);
            let a = ui.add(fade_drag(&mut fade_in, shot.duration, "fade in "));
            let b = ui.add(fade_drag(&mut fade_out, shot.duration, "fade out "));
            if a.drag_started() || b.drag_started() {
                timeline.begin_gesture();
            }
            if a.changed() || b.changed() {
                let r = edit_cuts(
                    world,
                    panel,
                    timeline,
                    &CutEdit::Fade {
                        shot: i,
                        fade_in: Some(fade_in),
                        fade_out: Some(fade_out),
                    },
                );
                keep(timeline, r);
            }
            if a.drag_stopped() || b.drag_stopped() || a.lost_focus() || b.lost_focus() {
                end_gesture(world, timeline);
            }
            if i > 0
                && ui
                    .button(tr!("ed-seq-timeline-delete-cut", "Delete cut"))
                    .on_hover_text(tr!(
                        "ed-seq-timeline-the-cut-at-this-shot",
                        "The cut at this shot's start"
                    ))
                    .clicked()
            {
                let r = edit_cuts(world, panel, timeline, &CutEdit::Delete { cut: i - 1 });
                keep(timeline, r);
            }
        }
    });
}

fn fade_drag<'a>(value: &'a mut f32, max: f32, prefix: &'static str) -> egui::DragValue<'a> {
    egui::DragValue::new(value)
        .speed(0.01)
        .range(0.0..=max)
        .prefix(prefix)
}

// ---------------------------------------------------------------- agent methods

fn rpc(e: EditError) -> RpcError {
    let hint = match e.code {
        "seq_keys_bad_track" | "seq_keys_bad_key" | "seq_keys_not_keyed" => {
            "editor.seq_timeline_state lists the keyed tracks and their key times"
        }
        "seq_time_bad_text" => {
            "use seconds with s, whole frames with f, or hh:mm:ss:ff at the sequence frame rate"
        }
        "seq_time_selection" => "pass exactly one key or section endpoint, or select one in the timeline",
        "seq_keys_time_taken" => "move the keys by another delta, or move the key in the way too",
        "seq_keys_last_key" => "keep one key per track, or remove the track with editor.seq_track_edit",
        "seq_keys_no_track" => "add a track with the same name, or the same binding and property, first",
        "seq_keys_empty" => "select or copy keys first",
        "seq_cut_no_camera" => "pass `camera`, select a camera, or add one to the scene",
        "seq_cut_no_shots" => "op add creates the shot list",
        "seq_ripple_keys_in_span" => {
            "move or delete the keys and markers in the removed span first, or edit without ripple"
        }
        "seq_ripple_empties_track" => {
            "edit without ripple, or delete the track: a track keeps at least one key or section"
        }
        "seq_marker_bad_path" => "use a project-relative path ending in .csv, without `..`",
        "seq_length_bad" => "pass `end` as a positive number of seconds; a stretch needs keys or sections",
        _ => return crate::seq_curve_panel::rpc(e),
    };
    let class = match e.code {
        "seq_keys_bad_track" | "seq_keys_bad_key" => regia_agent::protocol::NOT_FOUND,
        _ => regia_agent::protocol::INVALID_PARAMS,
    };
    RpcError::new(class, e.code, e.message, hint)
}

fn with_timeline(
    world: &mut World,
    params: &Value,
    f: impl FnOnce(&mut World, &mut SeqCurvePanel, &mut SeqTimeline) -> Result<Value, RpcError>,
) -> Result<Value, RpcError> {
    let mut panel = world.remove_resource::<SeqCurvePanel>().unwrap_or_default();
    let mut timeline = world.remove_resource::<SeqTimeline>().unwrap_or_default();
    // An agent call is its own undo entry, even while a pointer drag is open.
    let live = timeline.gesture.take();
    let only_player = json!({ "player": params.get("player").cloned().unwrap_or(Value::Null) });
    let out = crate::seq_curve_panel::select(world, &mut panel, &only_player)
        .map_err(rpc)
        .and_then(|()| f(world, &mut panel, &mut timeline));
    timeline.gesture = live;
    world.insert_resource(timeline);
    world.insert_resource(panel);
    out
}

fn number(params: &Value, field: &str) -> Result<Option<f32>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|v| Some(v as f32))
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a number"))),
    }
}

fn exact_time_param(params: &Value, fps: f32, display: TimeDisplay) -> Result<f32, RpcError> {
    match (params.get("text"), params.get("time")) {
        (Some(Value::String(text)), None | Some(Value::Null)) => {
            parse_time_text(text, fps, display).map_err(rpc)
        }
        (None | Some(Value::Null), Some(_)) => need_number(params, "time", "exact time"),
        _ => Err(RpcError::invalid_params(
            "provide either text or numeric time for an exact time edit",
        )),
    }
}

fn need_number(params: &Value, field: &str, op: &str) -> Result<f32, RpcError> {
    number(params, field)?.ok_or_else(|| RpcError::invalid_params(format!("op `{op}` needs `{field}`")))
}

fn index_field(params: &Value, field: &str) -> Result<Option<usize>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|v| Some(v as usize))
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be an index"))),
    }
}

fn op_of(params: &Value) -> Result<&str, RpcError> {
    params
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`op` (a string) is required"))
}

/// The `keys` param: `[{ track, index }]` for a key, or `[{ track, index, end: "start"|"end" }]`
/// for a section start or end (a track by index or by name; the default selection holds both
/// kinds).
fn keys_param(sequence: &Sequence, params: &Value) -> Result<Option<Vec<MarkRef>>, RpcError> {
    let Some(list) = params.get("keys").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(list) = list.as_array() else {
        return Err(RpcError::invalid_params(
            "`keys` is an array of { track, index } or section refs { track, index, end }",
        ));
    };
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let track =
            match item.get("track") {
                Some(Value::String(name)) => sequence
                    .tracks
                    .iter()
                    .position(|t| &t.name == name)
                    .ok_or_else(|| {
                        rpc(EditError {
                            code: "seq_keys_bad_track",
                            message: format!("no track named `{name}`"),
                        })
                    })?,
                Some(v) => v
                    .as_u64()
                    .map(|v| v as usize)
                    .ok_or_else(|| RpcError::invalid_params("a key's `track` is an index or a track name"))?,
                None => return Err(RpcError::invalid_params("a key needs `track`")),
            };
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .ok_or_else(|| RpcError::invalid_params("a key needs `index`"))?;
        match item.get("end") {
            None | Some(Value::Null) => out.push(MarkRef::Key(KeyRef { track, index })),
            Some(Value::String(which)) if which == "start" => {
                out.push(MarkRef::SectionEnd {
                    track,
                    index,
                    end: false,
                });
            }
            Some(Value::String(which)) if which == "end" => {
                out.push(MarkRef::SectionEnd {
                    track,
                    index,
                    end: true,
                });
            }
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "a section ref's `end` is \"start\" or \"end\"; a key ref has no `end`",
                ));
            }
        }
    }
    Ok(Some(out))
}

fn keys_json(sequence: &Sequence, marks: &[MarkRef]) -> Value {
    marks
        .iter()
        .map(|m| match m {
            MarkRef::Key(k) => json!({
                "track": k.track,
                "name": sequence.tracks.get(k.track).map(|t| t.name.as_str()),
                "index": k.index,
                "time": key_time(sequence, *k),
            }),
            MarkRef::SectionEnd { track, index, end } => json!({
                "track": track,
                "name": sequence.tracks.get(*track).map(|t| t.name.as_str()),
                "index": index,
                "end": if *end { "end" } else { "start" },
                "time": mark_time(sequence, *m),
            }),
        })
        .collect()
}

/// A span of sequence time in seconds, both ends included; an open end reaches the sequence's own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeWindow {
    /// The earliest time in the window.
    pub from: f64,
    /// The latest time in the window.
    pub to: f64,
}

impl TimeWindow {
    /// Every time there is.
    pub const ALL: Self = Self {
        from: f64::NEG_INFINITY,
        to: f64::INFINITY,
    };

    /// The `from` / `to` parameters; `None` when neither is given.
    fn from_params(params: &Value) -> Result<Option<Self>, RpcError> {
        let end = |name: &str| match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_f64()
                .filter(|v| v.is_finite())
                .map(Some)
                .ok_or_else(|| RpcError::wrong_type(name, "a time in seconds")),
        };
        let (from, to) = (end("from")?, end("to")?);
        if from.is_none() && to.is_none() {
            return Ok(None);
        }
        let window = Self {
            from: from.unwrap_or(Self::ALL.from),
            to: to.unwrap_or(Self::ALL.to),
        };
        if window.from > window.to {
            return Err(RpcError::invalid_params("`from` must not be after `to`"));
        }
        Ok(Some(window))
    }

    /// Whether an instant is in the window.
    fn holds(self, time: f32) -> bool {
        // Key times are `f32`: the ends are rounded the same way, so `to: 1.1` keeps a key at 1.1.
        time >= self.from as f32 && time <= self.to as f32
    }

    /// Whether any part of the span `start..=end` is in the window.
    fn meets(self, start: f64, end: f64) -> bool {
        start as f32 <= self.to as f32 && end as f32 >= self.from as f32
    }
}

/// The timeline as JSON (what `editor.seq_timeline_state` returns). With a `window`, the keys,
/// sections, markers, cuts, shots and selected marks outside it are left out; every row stays, and
/// carries the index of each key it lists because a key reference counts from the track's first key.
pub fn state_json(
    world: &mut World,
    panel: &SeqCurvePanel,
    timeline: &SeqTimeline,
    window: Option<TimeWindow>,
) -> Value {
    let shown = window.unwrap_or(TimeWindow::ALL);
    let Some((entity, time, sequence, duration)) = player_state(world, panel) else {
        return json!({ "player": null });
    };
    let fps = fps_of(&sequence);
    let host = cut_host(world, panel);
    let shots = host.and_then(|h| shots_of(world, h));
    let thumbs_on = shot_thumbs::thumbs_enabled(world);
    let thumb_size = shot_thumbs::thumb_size(world);
    let cuts = shots.as_ref().map(|list| {
        json!({
            "host": host.map(CutHost::name),
            "cuts": cut_times(list).into_iter().filter(|t| shown.holds(*t)).collect::<Vec<_>>(),
            "shots": list.shots.iter().enumerate().filter(|(i, s)| {
                let start = list.shot_start(*i);
                shown.meets(start, start + f64::from(s.effective_duration()))
            }).map(|(i, s)| json!({
                "index": i,
                "name": s.name,
                "start": list.shot_start(i),
                "duration": s.duration,
                "fade_in": s.fade_in,
                "fade_out": s.fade_out,
                "thumbnail": shot_thumbs::shot_thumb_json(world, &timeline.shot_thumbs, list, i, Some(&sequence)),
            })).collect::<Vec<_>>(),
        })
    });
    let t = &timeline.transport;
    let selected: Vec<MarkRef> = timeline
        .selection
        .iter()
        .filter(|m| mark_time(&sequence, **m).is_none_or(|time| shown.holds(time)))
        .copied()
        .collect();
    let mut state = json!({
        "player": entity.to_bits(),
        "time": time,
        "duration": duration,
        "fps": fps,
        "timecode": timecode(time, fps),
        "frame": (f64::from(time) * f64::from(fps)).round() as i64,
        "transport": {
            "playing": t.playing,
            "rate": t.rate,
            "loop": t.looping,
            "range": t.range.map(|(a, b)| json!([a, b])),
            "display": match t.display { TimeDisplay::Timecode => "timecode", TimeDisplay::Frames => "frames" },
            "follow": t.follow,
        },
        "snap": timeline.snap,
        "ripple": timeline.ripple,
        "ripple_drop": timeline.ripple_drop,
        "scale_stretch": timeline.scale_stretch,
        "rows": rows(&sequence, &timeline.expanded).iter().filter(|r| r.component.is_none()).map(|r| {
            let track = &sequence.tracks[r.track];
            let sections = regia_framework::sequencer::sections::section_spans(&track.keys)
                .map(|spans| spans.iter().filter(|s| shown.meets(f64::from(s.start), f64::from(s.end))).map(|s| json!({
                    "index": s.index,
                    "start": s.start,
                    "end": s.end,
                    "label": s.label,
                })).collect::<Vec<_>>())
                .unwrap_or_default();
            let times = key_times(&sequence, r.track).unwrap_or_default();
            let mut row = json!({
                "track": r.track,
                "name": track.name,
                "kind": track.keys.kind(),
                "path_lane": path_lane::is_path_track(track),
                "sections": sections,
            });
            if window.is_some() {
                let (indexes, keys): (Vec<usize>, Vec<f32>) =
                    times.iter().copied().enumerate().filter(|(_, t)| shown.holds(*t)).unzip();
                row["key_count"] = json!(times.len());
                row["key_indexes"] = json!(indexes);
                row["keys"] = json!(keys);
            } else {
                row["keys"] = json!(times);
            }
            row
        }).collect::<Vec<_>>(),
        "path_lanes": path_lane::timeline_lanes_json(world, entity, &sequence),
        "selection": keys_json(&sequence, &selected),
        "clipboard": timeline.clipboard.as_ref().map_or(0, KeyClip::len),
        "markers": sequence.markers.iter().filter(|m| shown.holds(m.time)).map(|m| json!({ "name": m.name, "time": m.time, "payload": m.payload })).collect::<Vec<_>>(),
        "cuts": cuts,
        "shot_thumbnails": {
            "enabled": thumbs_on,
            "size": thumb_size.name(),
            "row_height": shot_thumbs::cut_row_height(thumbs_on, thumb_size, shots.is_some()),
        },
    });
    if let Some(window) = window {
        let end = |v: f64| v.is_finite().then_some(v);
        state["window"] = json!({ "from": end(window.from), "to": end(window.to) });
    }
    state
}

fn seq_timeline_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let window = TimeWindow::from_params(params)?;
    with_timeline(world, params, |world, panel, timeline| {
        Ok(state_json(world, panel, timeline, window))
    })
}

fn seq_keys(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = op_of(params)?.to_string();
    with_timeline(world, params, |world, panel, timeline| {
        let Some((_, playhead, sequence, _)) = player_state(world, panel) else {
            return Err(rpc(EditError {
                code: "seq_curve_no_player",
                message: "no sequence player exists".into(),
            }));
        };
        let given = keys_param(&sequence, params)?;
        let keys = given.clone().unwrap_or_else(|| timeline.selection.clone());
        let key_refs = |marks: &[MarkRef]| -> Vec<KeyRef> {
            marks
                .iter()
                .filter_map(|m| match m {
                    MarkRef::Key(k) => Some(*k),
                    MarkRef::SectionEnd { .. } => None,
                })
                .collect()
        };
        match op.as_str() {
            "select" => {
                let mut picked = keys;
                if let Some(range) = params.get("range").and_then(Value::as_array) {
                    let (Some(a), Some(b)) = (
                        range.first().and_then(Value::as_f64),
                        range.get(1).and_then(Value::as_f64),
                    ) else {
                        return Err(RpcError::invalid_params("`range` is [from, to] in seconds"));
                    };
                    let tracks: Vec<usize> = match params.get("tracks").and_then(Value::as_array) {
                        Some(list) => list
                            .iter()
                            .filter_map(Value::as_u64)
                            .map(|v| v as usize)
                            .collect(),
                        None => Vec::new(),
                    };
                    picked = marks_in_box(&sequence, &tracks, a as f32, b as f32);
                } else if given.is_none() {
                    picked = Vec::new();
                }
                for mark in &picked {
                    if mark_time(&sequence, *mark).is_none() {
                        return Err(rpc(EditError {
                            code: "seq_keys_bad_key",
                            message: match mark {
                                MarkRef::Key(k) => format!("no key {} on track {}", k.index, k.track),
                                MarkRef::SectionEnd { track, index, .. } => {
                                    format!("no section {index} on track {track}")
                                }
                            },
                        }));
                    }
                }
                match params.get("mode").and_then(Value::as_str).unwrap_or("replace") {
                    "replace" => timeline.selection = picked,
                    "add" => timeline.selection.extend(picked),
                    "toggle" => {
                        for key in picked {
                            if let Some(i) = timeline.selection.iter().position(|k| *k == key) {
                                timeline.selection.remove(i);
                            } else {
                                timeline.selection.push(key);
                            }
                        }
                    }
                    other => {
                        return Err(RpcError::invalid_params(format!(
                            "mode `{other}`: replace, add or toggle"
                        )));
                    }
                }
                timeline.selection.sort_unstable();
                timeline.selection.dedup();
            }
            "set_time" => {
                let time = exact_time_param(params, fps_of(&sequence), timeline.transport.display)?;
                edit_mark_time(world, panel, timeline, &keys, time).map_err(rpc)?;
            }
            "move" => {
                let mut delta = need_number(params, "delta", "move")?;
                let snap = params.get("snap").and_then(Value::as_bool).unwrap_or(false);
                if snap {
                    delta = snap_to_frame(delta, fps_of(&sequence));
                }
                // Keys and section ends move together through the same validated copy.
                edit_marks_move(world, panel, timeline, &keys, delta).map_err(rpc)?;
            }
            "scale" => {
                let factor = need_number(params, "factor", "scale")?;
                let pivot = number(params, "pivot")?.unwrap_or(playhead);
                // Keys and section ends scale together through one validated copy.
                // `stretch` is this call's choice (the toolbar's Stretch is not touched).
                let toolbar_stretch = timeline.scale_stretch;
                match params.get("stretch") {
                    None | Some(Value::Null) => {
                        timeline.scale_stretch = false;
                    }
                    Some(v) => {
                        timeline.scale_stretch = v
                            .as_bool()
                            .ok_or_else(|| RpcError::invalid_params("`stretch` is a boolean"))?;
                    }
                }
                let scaled = edit_marks_scale(world, panel, timeline, &keys, pivot, factor);
                timeline.scale_stretch = toolbar_stretch;
                scaled.map_err(rpc)?;
            }
            "delete" => {
                edit_keys(
                    world,
                    panel,
                    timeline,
                    &KeyBatch::Delete {
                        keys: key_refs(&keys),
                    },
                )
                .map_err(rpc)?;
                timeline.selection.clear();
            }
            "copy" => {
                timeline.selection = keys;
                copy_selection(world, panel, timeline).map_err(rpc)?;
            }
            "paste" => {
                let at = number(params, "time")?.unwrap_or(playhead);
                paste_at(world, panel, timeline, at).map_err(rpc)?;
            }
            "open_curve" => {
                if given.is_some() {
                    timeline.selection = keys;
                }
                open_in_curve_editor(panel, timeline).map_err(rpc)?;
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "op `{other}`: select, move, scale, delete, copy, paste or open_curve"
                )));
            }
        }
        let (_, _, sequence, _) =
            player_state(world, panel).unwrap_or((Entity::PLACEHOLDER, 0.0, sequence, 0.0));
        Ok(json!({
            "op": op,
            "selection": keys_json(&sequence, &timeline.selection),
            "clipboard": timeline.clipboard.as_ref().map_or(0, KeyClip::len),
            "curve_track": panel.track,
        }))
    })
}

fn marker_index(sequence: &Sequence, params: &Value) -> Result<usize, RpcError> {
    match params.get("marker") {
        Some(Value::String(name)) => sequence
            .markers
            .iter()
            .position(|m| &m.name == name)
            .ok_or_else(|| {
                rpc(EditError {
                    code: "seq_marker_bad_index",
                    message: format!("no marker named `{name}`"),
                })
            }),
        Some(v) => v
            .as_u64()
            .map(|v| v as usize)
            .ok_or_else(|| RpcError::invalid_params("`marker` is an index or a marker name")),
        None => Err(RpcError::invalid_params(
            "this op needs `marker` (an index or a name)",
        )),
    }
}

/// `editor.seq_length { end?, stretch?, player? }`.
fn seq_length(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let end = number(params, "end")?;
    let stretch = params.get("stretch").and_then(Value::as_bool).unwrap_or(false);
    if stretch && end.is_none() {
        return Err(RpcError::invalid_params("`stretch` needs `end`"));
    }
    with_timeline(world, params, |world, panel, timeline| {
        let duration = edit_sequence_length(world, panel, timeline, None, end, stretch).map_err(rpc)?;
        let length = player_of(world, panel)
            .and_then(|e| world.get::<SequencePlayer>(e))
            .and_then(|p| p.sequence().length);
        Ok(json!({
            "player": player_of(world, panel).map(Entity::to_bits),
            "duration": duration,
            "length": length,
        }))
    })
}

fn seq_marker_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = op_of(params)?.to_string();
    with_timeline(world, params, |world, panel, timeline| {
        let Some((_, playhead, sequence, _)) = player_state(world, panel) else {
            return Err(rpc(EditError {
                code: "seq_curve_no_player",
                message: "no sequence player exists".into(),
            }));
        };
        let text = |field: &str| params.get(field).and_then(Value::as_str).map(str::to_string);
        let mut csv_out = None;
        let index = match op.as_str() {
            "add" => Some(edit_marker(
                world,
                panel,
                timeline,
                MarkerOp::Add {
                    name: text("name"),
                    time: number(params, "time")?.unwrap_or(playhead),
                    payload: text("payload").unwrap_or_default(),
                },
            )),
            "move" => {
                let index = marker_index(&sequence, params)?;
                let time = need_number(params, "time", "move")?;
                Some(edit_marker(
                    world,
                    panel,
                    timeline,
                    MarkerOp::Move { index, time },
                ))
            }
            "rename" => {
                let index = marker_index(&sequence, params)?;
                let name =
                    text("name").ok_or_else(|| RpcError::invalid_params("op `rename` needs `name`"))?;
                Some(edit_marker(
                    world,
                    panel,
                    timeline,
                    MarkerOp::Rename { index, name },
                ))
            }
            "payload" => {
                let index = marker_index(&sequence, params)?;
                let payload = text("payload").unwrap_or_default();
                Some(edit_marker(
                    world,
                    panel,
                    timeline,
                    MarkerOp::Payload { index, payload },
                ))
            }
            "delete" => {
                let index = marker_index(&sequence, params)?;
                Some(edit_marker(world, panel, timeline, MarkerOp::Delete { index }))
            }
            "import_csv" => {
                let csv = match (text("csv"), text("path")) {
                    (Some(csv), _) => csv,
                    (None, Some(path)) => read_marker_csv(world, &path).map_err(rpc)?,
                    (None, None) => {
                        return Err(RpcError::invalid_params("op `import_csv` needs `csv` or `path`"));
                    }
                };
                Some(edit_marker(world, panel, timeline, MarkerOp::ImportCsv { csv }))
            }
            "export_csv" => {
                let csv = match text("path") {
                    Some(path) => export_markers_to(world, panel, &path),
                    None => export_markers(world, panel),
                }
                .map_err(rpc)?;
                csv_out = Some(csv);
                None
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "op `{other}`: add, move, rename, payload, delete, import_csv or export_csv"
                )));
            }
        };
        let index = index.transpose().map_err(rpc)?;
        if op != "import_csv" {
            timeline.marker = index;
        }
        let (_, _, sequence, _) =
            player_state(world, panel).unwrap_or((Entity::PLACEHOLDER, 0.0, sequence, 0.0));
        Ok(json!({
            "op": op,
            "marker": if op == "import_csv" { None } else { index },
            "markers": sequence.markers.iter().map(|m| json!({ "name": m.name, "time": m.time, "payload": m.payload })).collect::<Vec<_>>(),
            "csv": csv_out,
        }))
    })
}

fn seq_cut_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = op_of(params)?.to_string();
    with_timeline(world, params, |world, panel, timeline| {
        let playhead = player_state(world, panel).map_or(0.0, |(_, t, _, _)| t);
        let ripple = |params: &Value| {
            params
                .get("ripple")
                .and_then(Value::as_bool)
                .ok_or_else(|| RpcError::invalid_params("`ripple` is a boolean"))
        };
        let edit = match op.as_str() {
            "add" => {
                let camera = match params.get("camera") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_u64()
                            .and_then(Entity::try_from_bits)
                            .ok_or_else(|| RpcError::invalid_params("`camera` is an entity id"))?,
                    ),
                };
                let pose = camera_pose(world, camera).map_err(rpc)?;
                CutEdit::Add {
                    time: number(params, "time")?.unwrap_or(playhead),
                    pose,
                    ripple: match params.get("ripple") {
                        None | Some(Value::Null) => false,
                        Some(_) => ripple(params)?,
                    },
                }
            }
            "move" => CutEdit::Move {
                cut: index_field(params, "cut")?
                    .ok_or_else(|| RpcError::invalid_params("op `move` needs `cut`"))?,
                time: need_number(params, "time", "move")?,
                ripple: match params.get("ripple") {
                    None | Some(Value::Null) => false,
                    Some(_) => ripple(params)?,
                },
            },
            "trim" => CutEdit::Trim {
                shot: index_field(params, "shot")?
                    .ok_or_else(|| RpcError::invalid_params("op `trim` needs `shot`"))?,
                duration: need_number(params, "duration", "trim")?,
                ripple: match params.get("ripple") {
                    None | Some(Value::Null) => false,
                    Some(_) => ripple(params)?,
                },
            },
            "delete" => CutEdit::Delete {
                cut: index_field(params, "cut")?
                    .ok_or_else(|| RpcError::invalid_params("op `delete` needs `cut`"))?,
            },
            "fade" => CutEdit::Fade {
                shot: index_field(params, "shot")?
                    .ok_or_else(|| RpcError::invalid_params("op `fade` needs `shot`"))?,
                fade_in: number(params, "fade_in")?,
                fade_out: number(params, "fade_out")?,
            },
            other => {
                return Err(RpcError::invalid_params(format!(
                    "op `{other}`: add, move, trim, delete or fade"
                )));
            }
        };
        // `drop_removed` is this call's choice (the toolbar's Drop is not touched).
        let toolbar_drop = timeline.ripple_drop;
        match params.get("drop_removed") {
            None | Some(Value::Null) => {
                timeline.ripple_drop = false;
            }
            Some(v) => {
                timeline.ripple_drop = v
                    .as_bool()
                    .ok_or_else(|| RpcError::invalid_params("`drop_removed` is a boolean"))?;
            }
        }
        let shot = edit_cuts(world, panel, timeline, &edit);
        timeline.ripple_drop = toolbar_drop;
        let shot = shot.map_err(rpc)?;
        let mut state = state_json(world, panel, timeline, None);
        Ok(json!({ "op": op, "shot": shot, "cuts": state["cuts"].take() }))
    })
}

fn seq_transport(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = op_of(params)?.to_string();
    with_timeline(world, params, |world, panel, timeline| {
        let parsed = match op.as_str() {
            "play" => TransportOp::Play,
            "reverse" => TransportOp::Reverse,
            "pause" => TransportOp::Pause,
            "toggle" => TransportOp::Toggle,
            "stop" => TransportOp::Stop,
            "seek" => {
                let Some((_, _, sequence, _)) = player_state(world, panel) else {
                    return Err(rpc(EditError {
                        code: "seq_curve_no_player",
                        message: "no sequence player exists".into(),
                    }));
                };
                TransportOp::Seek(exact_time_param(
                    params,
                    fps_of(&sequence),
                    timeline.transport.display,
                )?)
            }
            "step" => TransportOp::Step(
                params
                    .get("frames")
                    .and_then(Value::as_i64)
                    .unwrap_or(1)
                    .clamp(-100_000, 100_000) as i32,
            ),
            "home" => TransportOp::Home,
            "end" => TransportOp::End,
            "loop" => TransportOp::Loop(
                params
                    .get("on")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| RpcError::invalid_params("op `loop` needs `on`"))?,
            ),
            "range" => match (number(params, "in")?, number(params, "out")?) {
                (Some(a), Some(b)) => TransportOp::Range(Some((a, b))),
                (None, None) => TransportOp::Range(None),
                _ => {
                    return Err(RpcError::invalid_params(
                        "op `range` needs both `in` and `out`, or neither",
                    ));
                }
            },
            "snap" => TransportOp::Snap(
                params
                    .get("on")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| RpcError::invalid_params("op `snap` needs `on`"))?,
            ),
            "follow" => TransportOp::Follow(
                params
                    .get("on")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| RpcError::invalid_params("op `follow` needs `on`"))?,
            ),
            "display" => TransportOp::Display(match params.get("mode").and_then(Value::as_str) {
                Some("timecode") => TimeDisplay::Timecode,
                Some("frames") => TimeDisplay::Frames,
                _ => {
                    return Err(RpcError::invalid_params(
                        "op `display` needs `mode`: timecode or frames",
                    ));
                }
            }),
            "tick" => TransportOp::Tick(need_number(params, "dt", "tick")?),
            "shuttle" => {
                let speed = need_number(params, "speed", "shuttle")?;
                transport_shuttle(world, panel, timeline, speed).map_err(rpc)?;
                let mut state = state_json(world, panel, timeline, None);
                return Ok(json!({
                    "op": op,
                    "time": state["time"].take(),
                    "timecode": state["timecode"].take(),
                    "frame": state["frame"].take(),
                    "transport": state["transport"].take(),
                }));
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "op `{other}`: play, reverse, pause, toggle, stop, seek, step, home, end, loop, range, display, snap, follow, tick or shuttle"
                )));
            }
        };
        transport(world, panel, timeline, parsed).map_err(rpc)?;
        let mut state = state_json(world, panel, timeline, None);
        Ok(json!({
            "op": op,
            "time": state["time"].take(),
            "timecode": state["timecode"].take(),
            "frame": state["frame"].take(),
            "transport": state["transport"].take(),
        }))
    })
}

const fn param(
    name: &'static str,
    kind: &'static str,
    required: bool,
    description: &'static str,
) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const PLAYER: ParamSchema = param(
    "player",
    "integer",
    false,
    "The sequence player entity (default: the panel's, else the first).",
);

const STATE_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "from",
        "number",
        false,
        "Only what is at or after this time, in seconds: keys, sections, markers, cuts, shots and the \
         selection. Default: the start.",
    ),
    param(
        "to",
        "number",
        false,
        "Only what is at or before this time, in seconds. Default: the end.",
    ),
];

const KEYS_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "op",
        "string",
        true,
        "select, move, set_time, scale, delete, copy, paste or open_curve.",
    ),
    param(
        "keys",
        "array",
        false,
        "[{ track, index }] (track: an index or a track name) or section refs [{ track, index, \
         end: \"start\"|\"end\" }]. Default: the selection.",
    ),
    param(
        "mode",
        "string",
        false,
        "select: replace (default), add or toggle.",
    ),
    param(
        "range",
        "array",
        false,
        "select: [from, to] seconds, a box over `tracks` (default every track); replaces `keys`.",
    ),
    param(
        "tracks",
        "array",
        false,
        "select with range: the track indices the box covers.",
    ),
    param("delta", "number", false, "move: seconds (required for move)."),
    param("snap", "boolean", false, "move: round the delta to whole frames."),
    param(
        "factor",
        "number",
        false,
        "scale: required, greater than zero (keys and section ends; a section with both ends given stretches).",
    ),
    param(
        "pivot",
        "number",
        false,
        "scale: seconds (default: the playhead).",
    ),
    param(
        "stretch",
        "boolean",
        false,
        "scale: a section with both ends given also keeps all its content (a clip or sub-sequence \
         speed and an audio time scale are divided by the factor) instead of playing more or less \
         of it (default false; the toolbar's Stretch is not changed). A rate out of range refuses \
         (seq_section_out_of_range).",
    ),
    param(
        "time",
        "number",
        false,
        "paste: seconds (default: the playhead); set_time: exact seconds, instead of text.",
    ),
    param(
        "text",
        "string",
        false,
        "set_time: exact time text (s, f, hh:mm:ss:ff); exactly one key or section endpoint.",
    ),
];

const LENGTH_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "end",
        "number",
        false,
        "The sequence's new end, seconds (omit or null: clear the explicit length).",
    ),
    param(
        "stretch",
        "boolean",
        false,
        "Scale every time in the sequence to end at `end` instead of cropping or extending it (the Alt-drag).",
    ),
];

const MARKER_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "op",
        "string",
        true,
        "add, move, rename, payload, delete, import_csv or export_csv.",
    ),
    param(
        "marker",
        "integer|string",
        false,
        "The marker: an index or a name (not for add).",
    ),
    param("name", "string", false, "add (default marker<n>), rename."),
    param(
        "time",
        "number",
        false,
        "add (default: the playhead), move: seconds.",
    ),
    param("payload", "string", false, "add, payload."),
    param("csv", "string", false, "import_csv: the sheet's text."),
    param(
        "path",
        "string",
        false,
        "import_csv, export_csv: a project-relative .csv file (export without one returns the text).",
    ),
];

const CUT_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param("op", "string", true, "add, move, trim, delete or fade."),
    param(
        "time",
        "number",
        false,
        "add (default: the playhead), move: seconds.",
    ),
    param(
        "camera",
        "integer",
        false,
        "add: the camera entity (default: the selected camera, else the active one).",
    ),
    param(
        "cut",
        "integer",
        false,
        "move, delete: the cut index (between shot cut and cut + 1).",
    ),
    param("shot", "integer", false, "trim, fade: the shot index."),
    param("duration", "number", false, "trim: seconds, greater than zero."),
    param("fade_in", "number", false, "fade: seconds (omitted keeps it)."),
    param("fade_out", "number", false, "fade: seconds (omitted keeps it)."),
    param(
        "ripple",
        "boolean",
        false,
        "add, move, trim: shift every later cut, and the sequence's keys and markers after the \
         edge's old place, by the edit's delta (default false; one undo entry). Shortening refuses \
         keys or markers in the removed span (seq_ripple_keys_in_span). An add splits a shot in \
         place, so its ripple delta is zero.",
    ),
    param(
        "drop_removed",
        "boolean",
        false,
        "add, move, trim with `ripple`: a shortening ripple drops the keys, markers and sections that \
         start in the removed span instead of refusing (a section that runs past the edge, or a drop \
         that would leave a track empty, still refuses: seq_ripple_keys_in_span, \
         seq_ripple_empties_track). Default false.",
    ),
];

const TRANSPORT_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "op",
        "string",
        true,
        "play, reverse, pause, toggle, stop, seek, step, home, end, loop, range, display, snap, follow or tick.",
    ),
    param("time", "number", false, "seek: seconds, instead of text."),
    param(
        "text",
        "string",
        false,
        "seek: exact seconds (s), whole frames (f) or hh:mm:ss:ff; bare values use the display mode.",
    ),
    param(
        "frames",
        "integer",
        false,
        "step: frames (default 1; negative steps back).",
    ),
    param("on", "boolean", false, "loop, snap, follow."),
    param(
        "in",
        "number",
        false,
        "range: the in point, seconds (omit both to clear).",
    ),
    param("out", "number", false, "range: the out point, seconds."),
    param("mode", "string", false, "display: timecode or frames."),
    param(
        "dt",
        "number",
        false,
        "tick: seconds to advance a playing transport.",
    ),
    param(
        "speed",
        "number",
        false,
        "shuttle: signed playback speed in -4..=4 (0 pauses).",
    ),
];

/// The agent methods of the timeline.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.seq_timeline_state",
                tool: "seq_timeline_state",
                description: "The sequencer timeline of the Sequence Curves tab: the playhead (seconds, timecode, \
                    frame), the transport, every track's key times or sections, the key and section-mark selection \
                    and clipboard, the markers, and the shot list's cuts and fades. `from` / `to` read a \
                    window of time instead of the whole timeline: a section or shot that reaches into the window \
                    is listed whole, and each row lists `key_indexes`, the index of each key it returns, for \
                    editor.seq_keys references.",
                params: STATE_PARAMS,
                result: "{ player, time, duration, fps, timecode, frame, transport, snap, ripple, rows: [{ track, \
                    name, kind, keys, key_indexes?, key_count?, sections: [{ index, start, end, label }] }], \
                    selection, clipboard, markers, cuts: { host, cuts, shots } | null, window? }",
                mutating: false,
                permission: Permission::Read,
            },
            seq_timeline_state as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_keys",
                tool: "seq_keys",
                description: "Dope-sheet edits across tracks: select (keys, or a time range over tracks), move by a \
                    delta, set_time on one key or section endpoint, scale about a pivot, delete, copy, paste at a time (also into another player), \
                    open_curve (show the first selected track in the curve editor). A key reference is \
                    { track, index }; a section track's start or end is { track, index, end: \"start\"|\"end\" } and \
                    moves, scales, copies (the whole section) and pastes with the keys. Each edit is validated on \
                    a copy and is one undo entry.",
                params: KEYS_PARAMS,
                result: "{ op, selection: [{ track, name, index, time } | { track, name, index, end, time }], \
                    clipboard, curve_track }",
                mutating: true,
                permission: Permission::EditScene,
            },
            seq_keys as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_length",
                tool: "seq_length",
                description: "Move the end of the sequence (the ruler's end handle): `end` sets the saved length \
                    (shorter crops what plays, longer holds the last values); with `stretch` every key, section, \
                    marker and spawnable time scales so the sequence ends at `end` (the Alt-drag); no `end` clears \
                    the length (the content's end again). One undo entry; Save writes `length` (.seq.ron v7).",
                params: LENGTH_PARAMS,
                result: "{ player, duration, length }",
                mutating: true,
                permission: Permission::EditScene,
            },
            seq_length as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_marker_edit",
                tool: "seq_marker_edit",
                description: "Edit the sequence's markers on the timeline: add (at the playhead by default), move, \
                    rename, payload, delete, import_csv and export_csv (the marker sheet). One undo entry each.",
                params: MARKER_PARAMS,
                result: "{ op, marker, markers: [{ name, time, payload }], csv }",
                mutating: true,
                permission: Permission::EditScene,
            },
            seq_marker_edit as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_cut_edit",
                tool: "seq_cut_edit",
                description: "Edit the camera cuts and fades of the player's shot list (or the loaded ShotPlayer \
                    list): add a cut at a time from a camera (creates the list when there is none), move a cut, \
                    trim a shot, delete a cut, set a shot's fades. `ripple: true` (add, move, trim) shifts every \
                    later cut and the sequence's keys and markers after the edit point by the edit's delta, as one \
                    undo entry. One undo entry each.",
                params: CUT_PARAMS,
                result: "{ op, shot, cuts: { host, cuts, shots: [{ name, start, duration, fade_in, fade_out }] } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            seq_cut_edit as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_transport",
                tool: "seq_transport",
                description: "The timeline's transport: play, reverse, pause, toggle, stop, seek, step frames, \
                    home and end of the play range, loop, the in/out range (panel state, not saved), timecode or \
                    frames display, snap and follow toggles, and tick (advance a playing transport by dt \
                    seconds, as each frame does).",
                params: TRANSPORT_PARAMS,
                result: "{ op, time, timecode, frame, transport: { playing, rate, loop, range, display, follow } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            seq_transport as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_track_filter",
                tool: "seq_track_filter",
                description: "The track list's filter on the timeline: text matched against track and binding \
                    names (case-insensitive), the kinds shown, and the selected-only and keyed-only switches. \
                    Sets the fields given (`clear` resets first) and lists the tracks it shows. View state: the \
                    sequence and the undo stack do not change.",
                params: FILTER_PARAMS,
                result: "{ filter: { text, kinds, selected_only, keyed_only }, shown, total, tracks: [{ track, \
                    name, kind }] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            filter::seq_track_filter as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_waveform",
                tool: "seq_waveform",
                description: "The waveform an audio or spatial audio section draws on the timeline at the current \
                    zoom: one [min, max] pair and RMS level per column (a point wide), decoded from source PCM \
                    and cached atomically on disk. `columns` is the section's width in points at this zoom; \
                    `peaks` and `rms` hold the first `max_columns` of them.",
                params: WAVEFORM_PARAMS,
                result: "{ sound, cached, status, duration?, sample_rate?, levels?, pixels_per_second?, columns?, \
                    truncated?, cache_hits, cache_discards, peaks?: [[min, max]], rms?: [number], settled?, \
                    error? }",
                mutating: false,
                permission: Permission::Read,
            },
            waveform::seq_waveform as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_effect_state",
                tool: "seq_effect_state",
                description: "Deterministically evaluate the active particle-effect sections of a sequence \
                    at `time` (default: current playhead) through SequenceEffects and return live particle \
                    count, age, step, effective seed, cap status and state hash.",
                params: EFFECT_STATE_PARAMS,
                result: "{ player, time, fps, uncapped, stop_mode, effects: [{ path, track, section, target, \
                    effect, active, sim_time, age, step, seed, live_particles, capped, cap_steps, state_hash, \
                    resims, stop_mode, error }] }",
                mutating: false,
                permission: Permission::Read,
            },
            effects::seq_effect_state as Handler,
        ),
        (
            MethodSchema {
                name: "editor.seq_shot_thumbs",
                tool: "seq_shot_thumbs",
                description: "Inspect or refresh shot section thumbnails on demand, pin a thumbnail frame, or \
                    update the shot thumbnail display preferences (`seq.shot_thumbs`, `seq.shot_thumb_size`). \
                    Thumbnails are cached in the project derived-data folder and never modify sequence or shot files.",
                params: SHOT_THUMB_PARAMS,
                result: "{ op, enabled, size, row_height, renders, disk_hits, cache_dir, shots: [{ index, name, \
                    thumbnail: { status, frame, pinned_frame, hash, image_hash, cached_on_disk, camera_missing, \
                    source } }] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            shot_thumbs::seq_shot_thumbs as Handler,
        ),
    ]
}

const FILTER_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "text",
        "string",
        false,
        "Text a track's name or binding must contain (empty: any).",
    ),
    param(
        "kinds",
        "array",
        false,
        "Kind names to show (empty: all): transform, float, vec3, bool, clip, audio, spatial_audio, sub, \
         video, event, effect.",
    ),
    param(
        "selected_only",
        "boolean",
        false,
        "Show only tracks bound to selected entities or holding selected keys.",
    ),
    param(
        "keyed_only",
        "boolean",
        false,
        "Show only tracks with at least one key or section.",
    ),
    param(
        "clear",
        "boolean",
        false,
        "Reset the filter before applying the other fields.",
    ),
];

const WAVEFORM_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "track",
        "string",
        false,
        "The audio track, by name or index (default: the panel's track).",
    ),
    param(
        "section",
        "integer",
        false,
        "Section index on the track (default 0).",
    ),
    param(
        "max_columns",
        "integer",
        false,
        "Most [min, max] pairs to return, 1 to 4096 (default 256).",
    ),
    param(
        "allow_error",
        "boolean",
        false,
        "When true, return a settled decode failure as { status: \"failed\", error } instead of seq_waveform_no_sound.",
    ),
];

const EFFECT_STATE_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "track",
        "string",
        false,
        "Effect track name or index to filter (omit for every active effect track).",
    ),
    param(
        "section",
        "integer",
        false,
        "Section index on the track to filter.",
    ),
    param(
        "time",
        "number",
        false,
        "Sequence time in seconds to evaluate (default: the player's current playhead).",
    ),
    param(
        "uncapped",
        "boolean",
        false,
        "Disable the 600-step interactive re-simulation cap (default: false).",
    ),
    param(
        "stop_mode",
        "string",
        false,
        "Deactivation behavior outside sections: `clear` (default) or `stop_spawning`.",
    ),
];

const SHOT_THUMB_PARAMS: &[ParamSchema] = &[
    PLAYER,
    param(
        "op",
        "string",
        false,
        "Operation: `state` (default), `refresh`, `pin_frame` or `prefs`.",
    ),
    param(
        "shot",
        "string",
        false,
        "Shot index or name for `refresh` or `pin_frame`.",
    ),
    param(
        "all",
        "boolean",
        false,
        "Refresh every shot when `op` is `refresh`.",
    ),
    param(
        "use_playhead",
        "boolean",
        false,
        "For `refresh` on one shot, sample at the current playhead frame (must be inside the shot).",
    ),
    param(
        "frame",
        "integer",
        false,
        "For `pin_frame`, local frame index to pin (null resets to frame 0).",
    ),
    param(
        "enabled",
        "boolean",
        false,
        "For `prefs`, toggle shot thumbnail drawing (`seq.shot_thumbs`).",
    ),
    param(
        "size",
        "string",
        false,
        "For `prefs`, thumbnail size (`small`, `medium` or `large`; `seq.shot_thumb_size`).",
    ),
];

#[cfg(test)]
mod tests;
