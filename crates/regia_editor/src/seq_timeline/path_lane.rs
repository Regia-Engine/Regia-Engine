// SPDX-License-Identifier: MPL-2.0
//! Phase-B sequencer path-track authoring over `regia_animation::motion_synthesis` (ADR-15747):
//! dedicated timeline path-track lane rendering, speed profiles, project-editable typed verb
//! tables, saved `.synth.ron` constraint asset roundtrip, undoable authoring commands, and
//! runtime synthesis preview/write wired through `editor.seq_track_edit` and
//! `editor.seq_timeline_state`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use regia_agent::anim_synth::report_json;
use regia_agent::protocol::RpcError;
use regia_animation::AnimationClip;
use regia_animation::motion_matching::{MotionDatabase, MotionDatabases};
use regia_animation::motion_synthesis::{
    ConstraintError, KeyPose, KeyPoseTarget, PathPoint, SYNTH_CONSTRAINT_FORMAT_VERSION, SYNTH_MAX_DURATION,
    SYNTH_MAX_PATH_POINTS, SavedKeyPose, SavedPathPoint, SavedSynthSettings, SpeedPoint, SpeedProfile,
    SynthConstraintAsset, SynthReport, SynthSettings, SynthSource, VerbCue, VerbEntry, VerbTable,
    encode_clip_file, segment_speeds, synthesize_with_constraints,
};
use regia_animation::skeleton::Skeleton;
use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_framework::sequencer::edit::EditError;
use regia_framework::sequencer::edit::tracks::{TrackEdit, apply_track_edit};
use regia_framework::sequencer::{
    Channel, ChannelValue, ClipSection, Ease, Sequence, SequencePlayer, Track, Vec3Key,
};
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};
use crate::seq_curve_panel::{SeqCurvePanel, player_of, rpc};

/// Property path marking a Vec3 sequence track as a dedicated motion-synthesis path lane.
pub const SYNTH_PATH_PROPERTY: &str = regia_agent::anim_synth::SYNTH_PATH_PROPERTY;

const MAX_ASSET_BYTES: u64 = 16 << 20;

/// Returns `true` when `track` is a dedicated synthesis path track (`Vec3` on `anim.synth_path`).
#[must_use]
pub fn is_path_track(track: &Track) -> bool {
    matches!(track.keys, Channel::Vec3(_)) && track.property == SYNTH_PATH_PROPERTY
}

/// Returns `true` when `track` can supply a synthesis ground path (`anim.synth_path` or
/// `transform.position`).
#[must_use]
pub fn is_synth_source_track(track: &Track) -> bool {
    matches!(track.keys, Channel::Vec3(_))
        && (track.property == SYNTH_PATH_PROPERTY || track.property == "transform.position")
}

/// Per-track Phase-B synthesis authoring configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct PathLaneConfig {
    /// Constraint asset configuration (clip name, database path, speed profile, verb table, cues,
    /// poses, seed, and synthesis settings).
    pub asset: SynthConstraintAsset,
    /// Project-relative path of the saved `.synth.ron` constraint file, if any.
    pub constraint_path: String,
    /// Project-relative path of the synthesized `.cooked` output clip (empty => default).
    pub output_path: String,
    /// Project-relative path for saving/loading standalone `.verbs.ron` verb tables.
    pub verb_table_path: String,
}

impl PathLaneConfig {
    /// Creates a default lane config for a track named `track_name`.
    #[must_use]
    pub fn for_track(track_name: &str) -> Self {
        let safe_name: String = track_name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .collect();
        let name = if safe_name.is_empty() {
            "synth".to_string()
        } else {
            safe_name
        };
        let asset = SynthConstraintAsset {
            version: SYNTH_CONSTRAINT_FORMAT_VERSION,
            name: name.clone(),
            track: Some(track_name.to_string()),
            ..SynthConstraintAsset::default()
        };
        Self {
            asset,
            constraint_path: format!("anim/synth/{name}.synth.ron"),
            output_path: format!("anim/synth/{name}.cooked"),
            verb_table_path: "config/synth_verbs.ron".to_string(),
        }
    }
}

/// Summary of the most recent synthesis preview or write for a path lane (transient view state).
#[derive(Clone, Debug)]
pub struct LastSynthSummary {
    /// `true` when a `.cooked` clip file was written; `false` for preview.
    pub written: bool,
    /// Output path if written.
    pub output: Option<String>,
    /// Sequence time of the path track's first key, seconds.
    pub path_offset: f32,
    /// Measured synthesis report.
    pub report: SynthReport,
}

/// Transient UI input draft for the Path synthesis section of the timeline panel.
#[derive(Clone, Debug)]
pub struct PathLaneUiDraft {
    /// Draft speed-knot progress (`0..=1`).
    pub speed_progress: f32,
    /// Draft speed-knot ground speed (m/s).
    pub speed_value: f32,
    /// Draft verb name.
    pub verb_name: String,
    /// Draft motion-database tag mapped to `verb_name`.
    pub verb_tag: String,
    /// Draft optional default speed for `verb_name` (m/s).
    pub verb_speed: f32,
    /// Draft verb cue verb name to insert at playhead.
    pub cue_verb: String,
    /// Draft new path-track name.
    pub new_track_name: String,
    /// Draft new path-track binding name.
    pub new_track_binding: String,
}

impl Default for PathLaneUiDraft {
    fn default() -> Self {
        Self {
            speed_progress: 0.5,
            speed_value: 1.5,
            verb_name: String::new(),
            verb_tag: String::new(),
            verb_speed: 1.5,
            cue_verb: "crouch".to_string(),
            new_track_name: "hero_path".to_string(),
            new_track_binding: "hero".to_string(),
        }
    }
}

/// Editor resource holding Phase-B path-track authoring configs and transient synthesis summaries.
#[derive(Resource, Clone, Debug, Default)]
pub struct SeqPathAuthoring {
    /// Per-(player, track name) path authoring configuration.
    pub lanes: BTreeMap<(Entity, String), PathLaneConfig>,
    /// Last synthesis preview/write report per `(player, track name)`.
    pub last_reports: BTreeMap<(Entity, String), LastSynthSummary>,
    /// Transient UI input fields.
    pub ui: PathLaneUiDraft,
}

impl SeqPathAuthoring {
    /// Returns the stored configuration for `(player, track)`, or a default one when unedited.
    #[must_use]
    pub fn lane_or_default(&self, player: Entity, track: &str) -> PathLaneConfig {
        self.lanes
            .get(&(player, track.to_string()))
            .cloned()
            .unwrap_or_else(|| PathLaneConfig::for_track(track))
    }
}

/// Keeps a path lane's authoring config attached when its track is renamed.
pub fn on_track_renamed(world: &mut World, player: Entity, old_name: &str, new_name: &str) {
    let Some(mut authoring) = world.get_resource_mut::<SeqPathAuthoring>() else {
        return;
    };
    if let Some(mut cfg) = authoring.lanes.remove(&(player, old_name.to_string())) {
        cfg.asset.track = Some(new_name.to_string());
        authoring.lanes.insert((player, new_name.to_string()), cfg);
    }
    if let Some(report) = authoring.last_reports.remove(&(player, old_name.to_string())) {
        authoring
            .last_reports
            .insert((player, new_name.to_string()), report);
    }
}

/// One undo entry for a path-track authoring edit: restores both `SeqPathAuthoring` and (when
/// changed) the `SequencePlayer`'s sequence together.
pub struct SeqPathAuthorEdit {
    player: Entity,
    track: String,
    label: &'static str,
    before_lane: Option<PathLaneConfig>,
    after_lane: Option<PathLaneConfig>,
    sequence: Option<(Sequence, Sequence)>,
}

impl SeqPathAuthorEdit {
    fn swap_in(&self, world: &mut World, lane: Option<&PathLaneConfig>, sequence: Option<&Sequence>) {
        let mut authoring = world.get_resource_or_insert_with(SeqPathAuthoring::default);
        let key = (self.player, self.track.clone());
        match lane {
            Some(cfg) => {
                authoring.lanes.insert(key, cfg.clone());
            }
            None => {
                authoring.lanes.remove(&key);
            }
        }
        if let Some(seq) = sequence
            && let Some(mut player) = world.get_mut::<SequencePlayer>(self.player)
        {
            player.replace_sequence(seq.clone());
        }
        crate::seq_tracks::refresh_preview(world);
    }
}

impl EditorCommand for SeqPathAuthorEdit {
    fn apply(&mut self, world: &mut World) {
        let seq = self.sequence.as_ref().map(|(_, after)| after);
        self.swap_in(world, self.after_lane.as_ref(), seq);
    }

    fn revert(&mut self, world: &mut World) {
        let seq = self.sequence.as_ref().map(|(before, _)| before);
        self.swap_in(world, self.before_lane.as_ref(), seq);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.to_string()
    }
}

fn push_undo(world: &mut World, command: SeqPathAuthorEdit) {
    let mut undo = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    undo.seal();
    undo.push(Box::new(command));
    undo.seal();
}

fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, EditError> {
    Err(EditError {
        code,
        message: message.into(),
    })
}

fn from_constraint_err(err: ConstraintError) -> EditError {
    EditError {
        code: err.code(),
        message: err.to_string(),
    }
}

/// Builds a starter synthesis path track (`Channel::Vec3` on `anim.synth_path`) with two waypoints.
///
/// # Errors
///
/// Refuses empty track names or non-finite/non-increasing times.
pub fn starter_path_track(
    name: &str,
    binding: &str,
    start_time: f32,
    end_time: f32,
    end_pos: [f32; 3],
) -> Result<Track, EditError> {
    let name = name.trim();
    if name.is_empty() {
        return refuse("seq_track_empty_name", "path track name must not be empty");
    }
    if !(start_time.is_finite() && start_time >= 0.0) {
        return refuse(
            "synth_path_track",
            "path track start time must be finite and >= 0",
        );
    }
    if !(end_time.is_finite() && end_time > start_time) {
        return refuse(
            "synth_path_track",
            "path track end time must be greater than start time",
        );
    }
    if end_time - start_time > SYNTH_MAX_DURATION {
        return refuse(
            "synth_path_track",
            format!("path track duration exceeds {SYNTH_MAX_DURATION} s"),
        );
    }
    if !end_pos.iter().all(|v| v.is_finite()) {
        return refuse("synth_path_track", "path track endpoint must be finite");
    }
    Ok(Track {
        name: name.to_string(),
        target: binding.trim().to_string(),
        property: SYNTH_PATH_PROPERTY.to_string(),
        keys: Channel::Vec3(vec![
            Vec3Key::new(start_time, [0.0, 0.0, 0.0], Ease::Linear),
            Vec3Key::new(end_time, end_pos, Ease::Linear),
        ]),
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    })
}

/// Parameters for creating a starter synthesis path track on the active sequence.
#[derive(Debug, Clone, Copy)]
pub struct NewPathTrack<'a> {
    /// Unique track name within the sequence.
    pub name: &'a str,
    /// Target binding name (for example `"hero"`).
    pub binding: &'a str,
    /// Start time of the starter path span in seconds.
    pub start_time: f32,
    /// End time of the starter path span in seconds.
    pub end_time: f32,
    /// Endpoint world-space position `[x, y, z]` of the starter path.
    pub end_pos: [f32; 3],
    /// Optional insertion index in the track list.
    pub at: Option<usize>,
}

/// Adds a synthesis path track to the panel's sequence and initializes its [`PathLaneConfig`] as
/// one undo entry.
///
/// # Errors
///
/// Returns `seq_curve_no_player`, `seq_track_*`, or `synth_path_track` codes on invalid input.
pub fn add_path_track(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    spec: NewPathTrack<'_>,
) -> Result<usize, EditError> {
    let Some(player) = player_of(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let Some(before_seq) = world.get::<SequencePlayer>(player).map(|p| p.sequence().clone()) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let track = starter_path_track(
        spec.name,
        spec.binding,
        spec.start_time,
        spec.end_time,
        spec.end_pos,
    )?;
    let track_name = track.name.clone();
    let mut after_seq = before_seq.clone();
    let index = apply_track_edit(&mut after_seq, TrackEdit::Add { at: spec.at, track })?;
    if let Err(e) = after_seq.validate() {
        return refuse("seq_track_invalid", e.to_string());
    }
    let before_lane = world
        .get_resource::<SeqPathAuthoring>()
        .and_then(|a| a.lanes.get(&(player, track_name.clone())).cloned());
    let after_lane = PathLaneConfig::for_track(&track_name);
    let command = SeqPathAuthorEdit {
        player,
        track: track_name,
        label: "Add path track",
        before_lane,
        after_lane: Some(after_lane),
        sequence: Some((before_seq, after_seq)),
    };
    let seq_ref = command.sequence.as_ref().map(|(_, a)| a);
    command.swap_in(world, command.after_lane.as_ref(), seq_ref);
    push_undo(world, command);
    panel.player = Some(player);
    panel.track = index;
    panel.selected = None;
    panel.component = 0;
    Ok(index)
}

/// Samples a Vec3 synthesis path track in clip-relative time (matching ADR-11201 bounds),
/// returning `(points, first_key_sequence_time)`.
///
/// # Errors
///
/// Returns `seq_path_not_path_track` or `synth_path_track` when the track is not a valid path.
pub fn sample_path_track(track: &Track) -> Result<(Vec<PathPoint>, f32), EditError> {
    if !is_synth_source_track(track) {
        return refuse(
            "seq_path_not_path_track",
            format!(
                "track {:?} is not a Vec3 track on {:?} or \"transform.position\"",
                track.name, SYNTH_PATH_PROPERTY
            ),
        );
    }
    let Channel::Vec3(keys) = &track.keys else {
        return refuse("seq_path_not_path_track", "track is not a Vec3 track");
    };
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return refuse("synth_path_track", format!("track {:?} has no keys", track.name));
    };
    if keys.len() < 2 {
        return refuse(
            "synth_path_track",
            format!("track {:?} needs at least two keys", track.name),
        );
    }
    let start = first.time;
    let duration = last.time - start;
    if !duration.is_finite() || duration <= 0.0 || duration > SYNTH_MAX_DURATION {
        return refuse(
            "synth_path_track",
            format!(
                "track {:?} duration {duration} s is outside (0, {SYNTH_MAX_DURATION}]",
                track.name
            ),
        );
    }
    if keys.len() > SYNTH_MAX_PATH_POINTS {
        return refuse(
            "synth_path_track",
            format!(
                "track {:?} has more than {SYNTH_MAX_PATH_POINTS} keys",
                track.name
            ),
        );
    }
    let mut relative_keys = keys.clone();
    for key in &mut relative_keys {
        key.time -= start;
    }
    let mut times: Vec<f32> = relative_keys.iter().map(|k| k.time).collect();
    let steps = (duration / 0.25).ceil() as usize;
    times.extend((0..steps).map(|i| i as f32 * 0.25));
    times.sort_by(f32::total_cmp);
    times.dedup();
    if times.len() > SYNTH_MAX_PATH_POINTS {
        return refuse(
            "synth_path_track",
            format!(
                "track {:?} expands past {SYNTH_MAX_PATH_POINTS} path points",
                track.name
            ),
        );
    }
    let channel = Channel::Vec3(relative_keys);
    let path = times
        .iter()
        .map(|&time| {
            let ChannelValue::Vec3(v) = channel.sample(time) else {
                return PathPoint {
                    time,
                    position: Vec2::ZERO,
                    facing: None,
                };
            };
            PathPoint {
                time,
                position: Vec2::new(v[0], v[2]),
                facing: None,
            }
        })
        .collect();
    Ok((path, start))
}

fn project_file(world: &World, path: &str, suffix: &str) -> Result<(String, PathBuf), EditError> {
    let normalized = path.trim().replace('\\', "/");
    if normalized.is_empty() || !normalized.to_ascii_lowercase().ends_with(suffix) {
        return refuse(
            "seq_path_bad_path",
            format!("`{path}` must be a project-relative path ending in {suffix}"),
        );
    }
    let rel = Path::new(&normalized);
    if !rel
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return refuse(
            "seq_path_bad_path",
            format!("`{path}` must be a relative path without `..` or root prefixes"),
        );
    }
    let Some(root) = crate::seq_curve_panel::project_root(world) else {
        return refuse("seq_curve_no_project", "no project is open");
    };
    let full = root.join(rel);
    Ok((normalized, full))
}

fn read_capped(path: &Path, label: &str) -> Result<String, EditError> {
    let meta = std::fs::metadata(path).map_err(|e| EditError {
        code: "synth_constraint_io",
        message: format!("cannot read {label}: {e}"),
    })?;
    if meta.len() > MAX_ASSET_BYTES {
        return refuse(
            "synth_constraint_io",
            format!("{label} exceeds the {MAX_ASSET_BYTES}-byte limit"),
        );
    }
    std::fs::read_to_string(path).map_err(|e| EditError {
        code: "synth_constraint_io",
        message: format!("cannot read {label}: {e}"),
    })
}

fn commit_lane_edit(
    world: &mut World,
    player: Entity,
    track: &str,
    label: &'static str,
    mutate: impl FnOnce(&mut PathLaneConfig) -> Result<(), EditError>,
) -> Result<PathLaneConfig, EditError> {
    let before_lane = world
        .get_resource::<SeqPathAuthoring>()
        .and_then(|a| a.lanes.get(&(player, track.to_string())).cloned());
    let mut next = before_lane
        .clone()
        .unwrap_or_else(|| PathLaneConfig::for_track(track));
    mutate(&mut next)?;
    next.asset.validate().map_err(from_constraint_err)?;
    let command = SeqPathAuthorEdit {
        player,
        track: track.to_string(),
        label,
        before_lane,
        after_lane: Some(next.clone()),
        sequence: None,
    };
    command.swap_in(world, command.after_lane.as_ref(), None);
    push_undo(world, command);
    Ok(next)
}

/// Replaces the speed profile of `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses invalid profiles with `synth_bad_speed_profile` without mutating state.
pub fn set_speed_profile(
    world: &mut World,
    player: Entity,
    track: &str,
    profile: SpeedProfile,
) -> Result<PathLaneConfig, EditError> {
    profile.validate().map_err(from_constraint_err)?;
    commit_lane_edit(world, player, track, "Edit path speed profile", |cfg| {
        cfg.asset.speed_profile = profile;
        Ok(())
    })
}

/// Adds or replaces a speed knot on `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses invalid knots with `synth_bad_speed_profile`.
pub fn add_speed_point(
    world: &mut World,
    player: Entity,
    track: &str,
    point: SpeedPoint,
) -> Result<PathLaneConfig, EditError> {
    commit_lane_edit(world, player, track, "Add path speed knot", |cfg| {
        if let Some(existing) = cfg
            .asset
            .speed_profile
            .points
            .iter_mut()
            .find(|p| (p.progress - point.progress).abs() <= 1e-5)
        {
            existing.speed = point.speed;
        } else {
            cfg.asset.speed_profile.points.push(point);
            cfg.asset
                .speed_profile
                .points
                .sort_by(|a, b| a.progress.total_cmp(&b.progress));
        }
        cfg.asset.speed_profile.validate().map_err(from_constraint_err)
    })
}

/// Removes speed knot `index` on `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses out-of-range indices with `synth_bad_speed_profile`.
pub fn remove_speed_point(
    world: &mut World,
    player: Entity,
    track: &str,
    index: usize,
) -> Result<PathLaneConfig, EditError> {
    commit_lane_edit(world, player, track, "Remove path speed knot", |cfg| {
        if index >= cfg.asset.speed_profile.points.len() {
            return refuse(
                "synth_bad_speed_profile",
                format!("speed knot index {index} is out of range"),
            );
        }
        cfg.asset.speed_profile.points.remove(index);
        Ok(())
    })
}

/// Replaces the typed verb table of `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses invalid tables (`synth_bad_verb_table`, `synth_constraint_version`) or tables that
/// would orphan existing verb cues (`synth_unknown_verb`).
pub fn set_verb_table(
    world: &mut World,
    player: Entity,
    track: &str,
    table: VerbTable,
) -> Result<PathLaneConfig, EditError> {
    table.validate().map_err(from_constraint_err)?;
    commit_lane_edit(world, player, track, "Edit path verb table", |cfg| {
        cfg.asset.verb_table = table;
        Ok(())
    })
}

/// Inserts or updates one verb entry in `(player, track)`'s verb table as one undo entry.
///
/// # Errors
///
/// Refuses invalid verb or tag identifiers with `synth_bad_verb_table`.
pub fn set_verb_entry(
    world: &mut World,
    player: Entity,
    track: &str,
    entry: VerbEntry,
) -> Result<PathLaneConfig, EditError> {
    commit_lane_edit(world, player, track, "Set path verb entry", |cfg| {
        cfg.asset
            .verb_table
            .set_entry(entry)
            .map_err(from_constraint_err)?;
        Ok(())
    })
}

/// Removes `verb` from `(player, track)`'s verb table as one undo entry.
///
/// # Errors
///
/// Refuses unknown verbs (`synth_unknown_verb`) or verbs currently referenced by cues
/// (`synth_bad_verb_table`).
pub fn remove_verb_entry(
    world: &mut World,
    player: Entity,
    track: &str,
    verb: &str,
) -> Result<PathLaneConfig, EditError> {
    commit_lane_edit(world, player, track, "Remove path verb entry", |cfg| {
        if cfg.asset.verb_table.resolve(verb).is_none() {
            return refuse("synth_unknown_verb", format!("unknown verb {verb:?}"));
        }
        if cfg
            .asset
            .verbs
            .iter()
            .any(|cue| cue.verb.eq_ignore_ascii_case(verb.trim()))
        {
            return refuse(
                "synth_bad_verb_table",
                format!("verb {verb:?} is used by a cue; remove the cue first"),
            );
        }
        cfg.asset.verb_table.remove_verb(verb);
        Ok(())
    })
}

/// Resets `(player, track)`'s verb table to the default verbs (`walk`, `run`, `crouch`, `turn`)
/// as one undo entry.
///
/// # Errors
///
/// Refuses if an active cue references a custom verb missing from the default table.
pub fn reset_verb_table(world: &mut World, player: Entity, track: &str) -> Result<PathLaneConfig, EditError> {
    set_verb_table(world, player, track, VerbTable::default())
}

/// Adds a timed verb cue to `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses unknown verbs (`synth_unknown_verb`) or non-finite/negative times
/// (`synth_constraint_invalid`).
pub fn add_verb_cue(
    world: &mut World,
    player: Entity,
    track: &str,
    time: f32,
    verb: &str,
) -> Result<PathLaneConfig, EditError> {
    commit_lane_edit(world, player, track, "Add path verb cue", |cfg| {
        let trimmed = verb.trim();
        let canonical = cfg
            .asset
            .verb_table
            .resolve(trimmed)
            .map(|e| e.verb.clone())
            .ok_or_else(|| EditError {
                code: "synth_unknown_verb",
                message: format!("unknown verb {trimmed:?}"),
            })?;
        cfg.asset.verbs.push(VerbCue {
            time,
            verb: canonical,
        });
        cfg.asset.verbs.sort_by(|a, b| a.time.total_cmp(&b.time));
        Ok(())
    })
}

/// Removes verb cue `index` from `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses out-of-range indices with `synth_constraint_invalid`.
pub fn remove_verb_cue(
    world: &mut World,
    player: Entity,
    track: &str,
    index: usize,
) -> Result<PathLaneConfig, EditError> {
    commit_lane_edit(world, player, track, "Remove path verb cue", |cfg| {
        if index >= cfg.asset.verbs.len() {
            return refuse(
                "synth_constraint_invalid",
                format!("verb cue index {index} is out of range"),
            );
        }
        cfg.asset.verbs.remove(index);
        Ok(())
    })
}

/// Saves the path lane's [`SynthConstraintAsset`] (including sampled waypoints from the live
/// sequence track) atomically to a project-relative `.synth.ron` file.
///
/// # Errors
///
/// Returns `seq_path_bad_path`, `seq_curve_no_project`, `synth_path_track`,
/// `synth_constraint_*`, or `synth_constraint_io`.
pub fn save_constraint_asset(
    world: &mut World,
    player: Entity,
    track_index: usize,
    path: Option<&str>,
) -> Result<(String, usize), EditError> {
    let track = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.sequence().tracks.get(track_index).cloned())
        .ok_or_else(|| EditError {
            code: "seq_track_bad_index",
            message: format!("no track at index {track_index}"),
        })?;
    let (points, _) = sample_path_track(&track)?;
    let mut cfg = world
        .get_resource::<SeqPathAuthoring>()
        .map(|a| a.lane_or_default(player, &track.name))
        .unwrap_or_else(|| PathLaneConfig::for_track(&track.name));
    let target = path.unwrap_or(&cfg.constraint_path);
    let (rel, full) = project_file(world, target, ".synth.ron")?;
    cfg.asset.track = Some(track.name.clone());
    cfg.asset.path = points.into_iter().map(SavedPathPoint::from).collect();
    let ron = cfg.asset.to_ron().map_err(from_constraint_err)?;
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| EditError {
            code: "synth_constraint_io",
            message: format!("cannot create {}: {e}", parent.display()),
        })?;
    }
    crate::level_io::write_atomic(&full, ron.as_bytes()).map_err(|message| EditError {
        code: "synth_constraint_io",
        message,
    })?;
    let mut authoring = world.get_resource_or_insert_with(SeqPathAuthoring::default);
    let entry = authoring
        .lanes
        .entry((player, track.name))
        .or_insert_with(|| cfg.clone());
    entry.constraint_path = rel.clone();
    Ok((rel, ron.len()))
}

/// Loads a `.synth.ron` constraint asset onto `(player, track_index)` as one undo entry.
/// When `apply_path` is `true` and the file contains saved waypoints, the track's Vec3 keys are
/// updated (respecting track lock) in the same undo step.
///
/// # Errors
///
/// Refuses invalid paths, I/O errors, bad versions, malformed RON, or locked tracks with zero
/// state mutation.
pub fn load_constraint_asset(
    world: &mut World,
    player: Entity,
    track_index: usize,
    path: &str,
    apply_path: bool,
) -> Result<PathLaneConfig, EditError> {
    let (rel, full) = project_file(world, path, ".synth.ron")?;
    let text = read_capped(&full, &rel)?;
    let parsed = SynthConstraintAsset::from_ron(&text).map_err(from_constraint_err)?;

    let Some(before_seq) = world.get::<SequencePlayer>(player).map(|p| p.sequence().clone()) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let Some(track) = before_seq.tracks.get(track_index) else {
        return refuse("seq_track_bad_index", format!("no track at index {track_index}"));
    };
    if !is_synth_source_track(track) {
        return refuse(
            "seq_path_not_path_track",
            format!("track {:?} is not a synthesis path track", track.name),
        );
    }
    let track_name = track.name.clone();
    let seq_change = if apply_path && !parsed.path.is_empty() {
        if track.locked {
            return refuse(
                "seq_track_locked",
                format!(
                    "track {:?} is locked; unlock it before loading path points",
                    track.name
                ),
            );
        }
        let offset = match &track.keys {
            Channel::Vec3(keys) => keys.first().map_or(0.0, |k| k.time),
            _ => 0.0,
        };
        let mut after_seq = before_seq.clone();
        after_seq.tracks[track_index].keys = Channel::Vec3(
            parsed
                .path
                .iter()
                .map(|p| Vec3Key::new(offset + p.time, [p.position[0], 0.0, p.position[1]], Ease::Linear))
                .collect(),
        );
        if let Err(e) = after_seq.validate() {
            return refuse("seq_track_invalid", e.to_string());
        }
        Some((before_seq, after_seq))
    } else {
        None
    };

    let before_lane = world
        .get_resource::<SeqPathAuthoring>()
        .and_then(|a| a.lanes.get(&(player, track_name.clone())).cloned());
    let mut after_lane = before_lane
        .clone()
        .unwrap_or_else(|| PathLaneConfig::for_track(&track_name));
    after_lane.asset = parsed;
    after_lane.asset.track = Some(track_name.clone());
    after_lane.constraint_path = rel;
    after_lane.output_path = format!("anim/synth/{}.cooked", after_lane.asset.name);

    let command = SeqPathAuthorEdit {
        player,
        track: track_name,
        label: "Load path constraints",
        before_lane,
        after_lane: Some(after_lane.clone()),
        sequence: seq_change,
    };
    let seq_ref = command.sequence.as_ref().map(|(_, a)| a);
    command.swap_in(world, command.after_lane.as_ref(), seq_ref);
    push_undo(world, command);
    Ok(after_lane)
}

/// Saves `(player, track)`'s [`VerbTable`] atomically to a project-relative `.ron` file.
///
/// # Errors
///
/// Refuses invalid paths or invalid verb tables.
pub fn save_verb_table_file(
    world: &mut World,
    player: Entity,
    track: &str,
    path: Option<&str>,
) -> Result<(String, usize), EditError> {
    let cfg = world
        .get_resource::<SeqPathAuthoring>()
        .map(|a| a.lane_or_default(player, track))
        .unwrap_or_else(|| PathLaneConfig::for_track(track));
    let target = path.unwrap_or(&cfg.verb_table_path);
    let (rel, full) = project_file(world, target, ".ron")?;
    let ron = cfg.asset.verb_table.to_ron().map_err(from_constraint_err)?;
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| EditError {
            code: "synth_constraint_io",
            message: format!("cannot create {}: {e}", parent.display()),
        })?;
    }
    crate::level_io::write_atomic(&full, ron.as_bytes()).map_err(|message| EditError {
        code: "synth_constraint_io",
        message,
    })?;
    let mut authoring = world.get_resource_or_insert_with(SeqPathAuthoring::default);
    let entry = authoring
        .lanes
        .entry((player, track.to_string()))
        .or_insert_with(|| cfg.clone());
    entry.verb_table_path = rel.clone();
    Ok((rel, ron.len()))
}

/// Loads a standalone `.ron` verb table onto `(player, track)` as one undo entry.
///
/// # Errors
///
/// Refuses invalid paths, I/O errors, unsupported versions, invalid tables, or tables that orphan
/// existing verb cues.
pub fn load_verb_table_file(
    world: &mut World,
    player: Entity,
    track: &str,
    path: &str,
) -> Result<PathLaneConfig, EditError> {
    let (rel, full) = project_file(world, path, ".ron")?;
    let text = read_capped(&full, &rel)?;
    let table = VerbTable::from_ron(&text).map_err(from_constraint_err)?;
    commit_lane_edit(world, player, track, "Load path verb table", |cfg| {
        cfg.asset.verb_table = table;
        cfg.verb_table_path = rel;
        Ok(())
    })
}

struct LoadedDb {
    database: Arc<MotionDatabase>,
    skeleton: Arc<Skeleton>,
    clips: Arc<[AnimationClip]>,
}

fn load_database(world: &mut World, path: &str) -> Result<LoadedDb, EditError> {
    let path = path.trim();
    if path.is_empty() {
        return refuse(
            "seq_path_no_database",
            "configure a motion database asset path before synthesizing",
        );
    }
    world.init_resource::<MotionDatabases>();
    let known = world
        .get_resource::<MotionDatabases>()
        .is_some_and(|d| d.get(path).is_some());
    if !known {
        let loaded = world.resource_scope(|world, mut databases: Mut<MotionDatabases>| {
            world
                .get_resource_mut::<regia_asset::AssetServer>()
                .map(|mut server| databases.load_from_server(&mut server, path).map(|_| ()))
        });
        match loaded {
            Some(Ok(())) => {}
            Some(Err(err)) => {
                return Err(EditError {
                    code: err.code(),
                    message: format!("motion database {path:?}: {err}"),
                });
            }
            None => {
                return refuse(
                    "unknown_database",
                    format!("no motion database asset named {path:?} is loaded"),
                );
            }
        }
    }
    let dbs = world.resource::<MotionDatabases>();
    let entry = dbs.get(path).ok_or_else(|| EditError {
        code: "unknown_database",
        message: format!("no motion database asset named {path:?}"),
    })?;
    match (&entry.skeleton, &entry.clips) {
        (Some(skeleton), Some(clips)) => Ok(LoadedDb {
            database: entry.database.clone(),
            skeleton: skeleton.clone(),
            clips: clips.clone(),
        }),
        _ => refuse(
            "database_not_playable",
            format!("motion database {path:?} has no skeleton or clips"),
        ),
    }
}

/// Runs runtime synthesis for `(player, track_index)`. When `write_output` is `false`, returns a
/// preview without writing any files. When `write_output` is `true`, encodes and writes the
/// cooked clip atomically via `write_new_temp` + rename and optionally inserts a clip section on
/// the sequence player as one undo entry when `place_section` is `true`.
///
/// # Errors
///
/// Returns typed `EditError` codes on invalid track, missing database, invalid constraints,
/// infeasible speed profile (`synth_infeasible`), or write failure.
pub fn run_synthesis(
    world: &mut World,
    player: Entity,
    track_index: usize,
    write_output: bool,
    output_override: Option<&str>,
    place_section: bool,
) -> Result<Value, EditError> {
    let track = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.sequence().tracks.get(track_index).cloned())
        .ok_or_else(|| EditError {
            code: "seq_track_bad_index",
            message: format!("no track at index {track_index}"),
        })?;
    let (raw_path, path_offset) = sample_path_track(&track)?;
    let cfg = world
        .get_resource::<SeqPathAuthoring>()
        .map(|a| a.lane_or_default(player, &track.name))
        .unwrap_or_else(|| PathLaneConfig::for_track(&track.name));

    let output_target = if write_output {
        let rel = match output_override {
            Some(p) if !p.trim().is_empty() => p.trim().to_string(),
            _ if !cfg.output_path.trim().is_empty() => cfg.output_path.trim().to_string(),
            _ => format!("anim/synth/{}.cooked", cfg.asset.name),
        };
        Some(project_file(world, &rel, ".cooked")?)
    } else {
        None
    };

    let loaded = load_database(world, &cfg.asset.database)?;
    let source = SynthSource {
        database: &loaded.database,
        skeleton: &loaded.skeleton,
        clips: &loaded.clips,
    };
    let (compiled, result) = synthesize_with_constraints(&source, &cfg.asset, Some(&raw_path), &mut |_| true)
        .map_err(from_constraint_err)?;

    let mut written_info: Option<(String, usize)> = None;
    if let Some((rel, full)) = output_target {
        let bytes = encode_clip_file(&result.clip).map_err(|message| EditError {
            code: "synth_write_failed",
            message,
        })?;
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EditError {
                code: "synth_write_failed",
                message: format!("cannot create {}: {e}", parent.display()),
            })?;
        }
        let tmp = full.with_extension(format!("cooked.tmp{}", std::process::id()));
        regia_agent::req_path::write_new_temp(&tmp, &bytes).map_err(|e| EditError {
            code: "synth_write_failed",
            message: format!("cannot write {rel}: {e}"),
        })?;
        if let Err(e) = std::fs::rename(&tmp, &full) {
            let _ = std::fs::remove_file(&tmp);
            return refuse("synth_write_failed", format!("cannot write {rel}: {e}"));
        }
        written_info = Some((rel.clone(), bytes.len()));

        if place_section
            && let Some(before_seq) = world.get::<SequencePlayer>(player).map(|p| p.sequence().clone())
        {
            let mut after_seq = before_seq.clone();
            let clip_track_name = format!("{}.synth_clip", track.name);
            let section = ClipSection {
                clip: rel.clone(),
                start: path_offset,
                end: path_offset + result.clip.duration,
                offset: 0.0,
                speed: 1.0,
                blend_in: 0.0,
                blend_out: 0.0,
                weight: 1.0,
                looping: false,
            };
            if let Some(existing) = after_seq
                .tracks
                .iter_mut()
                .find(|t| t.name == clip_track_name && matches!(t.keys, Channel::Clip(_)))
            {
                existing.keys = Channel::Clip(vec![section]);
            } else {
                after_seq.tracks.push(Track {
                    name: clip_track_name,
                    target: track.target.clone(),
                    property: String::new(),
                    keys: Channel::Clip(vec![section]),
                    enabled: true,
                    locked: false,
                    folder: None,
                    pre_extrap: Default::default(),
                    post_extrap: Default::default(),
                });
            }
            if after_seq.validate().is_ok() {
                let before_lane = world
                    .get_resource::<SeqPathAuthoring>()
                    .and_then(|a| a.lanes.get(&(player, track.name.clone())).cloned());
                let mut after_lane = cfg.clone();
                after_lane.output_path = rel;
                let cmd = SeqPathAuthorEdit {
                    player,
                    track: track.name.clone(),
                    label: "Synthesize path clip",
                    before_lane,
                    after_lane: Some(after_lane),
                    sequence: Some((before_seq, after_seq)),
                };
                let seq_ref = cmd.sequence.as_ref().map(|(_, a)| a);
                cmd.swap_in(world, cmd.after_lane.as_ref(), seq_ref);
                push_undo(world, cmd);
            }
        }
    }

    let summary = LastSynthSummary {
        written: written_info.is_some(),
        output: written_info.as_ref().map(|(p, _)| p.clone()),
        path_offset,
        report: result.report.clone(),
    };
    world
        .get_resource_or_insert_with(SeqPathAuthoring::default)
        .last_reports
        .insert((player, track.name.clone()), summary);

    let mut out = json!({
        "applied": true,
        "action": if write_output { "synthesize" } else { "preview" },
        "track": track.name,
        "database": cfg.asset.database,
        "name": compiled.name,
        "seed": compiled.seed,
        "path_offset": path_offset,
        "compiled_path_points": compiled.path.len(),
        "report": report_json(&result.report),
        "clip": {
            "name": result.clip.name,
            "duration": result.clip.duration,
            "sample_rate": result.clip.sample_rate,
            "tracks": result.clip.tracks.len(),
        },
        "written": written_info.is_some(),
    });
    if let Some((rel, bytes)) = written_info {
        out["output"] = json!(rel);
        out["bytes"] = json!(bytes);
    }
    Ok(out)
}

// ---- JSON serialization helpers ----

fn settings_json(s: SavedSynthSettings) -> Value {
    json!({
        "beam_width": s.beam_width,
        "candidates": s.candidates,
        "decision_interval": s.decision_interval,
        "transition_cost": s.transition_cost,
        "transition_pose_weight": s.transition_pose_weight,
        "pose_threshold": s.pose_threshold,
        "position_weight": s.position_weight,
        "facing_weight": s.facing_weight,
        "key_pose_weight": s.key_pose_weight,
        "key_pose_lookahead": s.key_pose_lookahead,
        "lookahead_weight": s.lookahead_weight,
        "blend_time": s.blend_time,
        "foot_lock": s.foot_lock,
        "foot_release": s.foot_release,
        "speed_margin": s.speed_margin,
    })
}

fn lane_state_json(world: &World, player: Entity, track: &Track, cfg: &PathLaneConfig) -> Value {
    let sampled = sample_path_track(track).ok();
    let (path_points, path_offset, speeds) = match &sampled {
        Some((raw, offset)) => {
            let retimed = cfg
                .asset
                .speed_profile
                .retime_path(raw)
                .unwrap_or_else(|_| raw.clone());
            let speeds = segment_speeds(&retimed);
            (retimed.len(), Some(*offset), speeds)
        }
        None => (0, None, Vec::new()),
    };
    let last_report = world
        .get_resource::<SeqPathAuthoring>()
        .and_then(|a| a.last_reports.get(&(player, track.name.clone())))
        .map(|s| {
            json!({
                "written": s.written,
                "output": s.output,
                "path_offset": s.path_offset,
                "report": report_json(&s.report),
            })
        });
    json!({
        "track": track.name,
        "property": track.property,
        "database": cfg.asset.database,
        "name": cfg.asset.name,
        "seed": cfg.asset.seed,
        "constraint_path": cfg.constraint_path,
        "output_path": cfg.output_path,
        "verb_table_path": cfg.verb_table_path,
        "speed_profile": {
            "points": cfg.asset.speed_profile.points.iter().map(|p| json!({
                "progress": p.progress,
                "speed": p.speed,
            })).collect::<Vec<_>>(),
        },
        "verb_table": {
            "version": cfg.asset.verb_table.version,
            "entries": cfg.asset.verb_table.entries.iter().map(|e| json!({
                "verb": e.verb,
                "tag": e.tag,
                "default_speed": e.default_speed,
            })).collect::<Vec<_>>(),
        },
        "verbs": cfg.asset.verbs.iter().map(|c| json!({
            "time": c.time,
            "verb": c.verb,
        })).collect::<Vec<_>>(),
        "poses": cfg.asset.poses.iter().map(|p| match &p.target {
            regia_animation::motion_synthesis::SavedKeyPoseTarget::Frame { clip, frame } => {
                json!({ "t": p.time, "clip": clip, "frame": frame })
            }
            regia_animation::motion_synthesis::SavedKeyPoseTarget::Tag(tag) => {
                json!({ "t": p.time, "tag": tag })
            }
        }).collect::<Vec<_>>(),
        "settings": settings_json(cfg.asset.settings),
        "path_points": path_points,
        "path_offset": path_offset,
        "segment_speeds": speeds,
        "last_report": last_report,
    })
}

/// Summary list of every synthesis path lane on `sequence` for `editor.seq_timeline_state`.
#[must_use]
pub fn timeline_lanes_json(world: &World, player: Entity, sequence: &Sequence) -> Vec<Value> {
    let authoring = world.get_resource::<SeqPathAuthoring>();
    sequence
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| is_path_track(t))
        .map(|(idx, track)| {
            let cfg = authoring
                .map(|a| a.lane_or_default(player, &track.name))
                .unwrap_or_else(|| PathLaneConfig::for_track(&track.name));
            let mut item = lane_state_json(world, player, track, &cfg);
            item["index"] = json!(idx);
            item
        })
        .collect()
}

// ---- Agent JSON parsers ----

fn parse_f32(value: &Value, field: &str) -> Result<f32, RpcError> {
    value
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a finite number")))
}

fn parse_speed_point(value: &Value, what: &str) -> Result<SpeedPoint, RpcError> {
    let progress = value
        .get("progress")
        .ok_or_else(|| RpcError::invalid_params(format!("`{what}.progress` is required")))
        .and_then(|v| parse_f32(v, &format!("{what}.progress")))?;
    let speed = value
        .get("speed")
        .ok_or_else(|| RpcError::invalid_params(format!("`{what}.speed` is required")))
        .and_then(|v| parse_f32(v, &format!("{what}.speed")))?;
    Ok(SpeedPoint { progress, speed })
}

fn parse_speed_profile(value: &Value) -> Result<SpeedProfile, RpcError> {
    let list = match value {
        Value::Array(items) => items,
        Value::Object(map) => map
            .get("points")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::invalid_params("`value` must be an array of { progress, speed }"))?,
        _ => {
            return Err(RpcError::invalid_params(
                "`value` must be an array of { progress, speed }",
            ));
        }
    };
    let points = list
        .iter()
        .enumerate()
        .map(|(i, v)| parse_speed_point(v, &format!("speed_profile[{i}]")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SpeedProfile { points })
}

fn parse_verb_table(value: &Value) -> Result<VerbTable, RpcError> {
    let (version, list) = match value {
        Value::Array(items) => (
            regia_animation::motion_synthesis::VERB_TABLE_FORMAT_VERSION,
            items,
        ),
        Value::Object(map) => {
            let version = map
                .get("version")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(regia_animation::motion_synthesis::VERB_TABLE_FORMAT_VERSION);
            let entries = map
                .get("entries")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::invalid_params("`value.entries` must be an array"))?;
            (version, entries)
        }
        _ => {
            return Err(RpcError::invalid_params(
                "`value` must be an array of { verb, tag, default_speed? } or { version?, entries }",
            ));
        }
    };
    let mut entries = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let verb = item
            .get("verb")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params(format!("entries[{i}].verb must be a string")))?
            .to_string();
        let tag = item
            .get("tag")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params(format!("entries[{i}].tag must be a string")))?
            .to_string();
        let default_speed = match item.get("default_speed") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_f32(v, &format!("entries[{i}].default_speed"))?),
        };
        entries.push(VerbEntry {
            verb,
            tag,
            default_speed,
        });
    }
    Ok(VerbTable { version, entries })
}

fn parse_poses(value: &Value) -> Result<Vec<SavedKeyPose>, RpcError> {
    let list = value
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`value` must be an array of key poses"))?;
    let mut out = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let time = item
            .get("t")
            .or_else(|| item.get("time"))
            .ok_or_else(|| RpcError::invalid_params(format!("poses[{i}].t is required")))
            .and_then(|v| parse_f32(v, &format!("poses[{i}].t")))?;
        let target = match (item.get("clip"), item.get("frame"), item.get("tag")) {
            (Some(clip), Some(frame), None) => KeyPoseTarget::Frame {
                clip: clip
                    .as_str()
                    .ok_or_else(|| RpcError::invalid_params(format!("poses[{i}].clip must be a string")))?
                    .to_string(),
                frame: frame
                    .as_u64()
                    .and_then(|f| usize::try_from(f).ok())
                    .ok_or_else(|| {
                        RpcError::invalid_params(format!("poses[{i}].frame must be an integer >= 0"))
                    })?,
            },
            (None, None, Some(tag)) => KeyPoseTarget::Tag(
                tag.as_str()
                    .ok_or_else(|| RpcError::invalid_params(format!("poses[{i}].tag must be a string")))?
                    .to_string(),
            ),
            _ => {
                return Err(RpcError::invalid_params(format!(
                    "poses[{i}] needs either `clip` and `frame`, or `tag`"
                )));
            }
        };
        out.push(SavedKeyPose::from(KeyPose { time, target }));
    }
    Ok(out)
}

fn apply_settings_patch(
    settings: &mut SavedSynthSettings,
    object: &serde_json::Map<String, Value>,
) -> Result<(), RpcError> {
    let mut live: SynthSettings = (*settings).into();
    for (key, value) in object {
        let what = format!("settings.{key}");
        let count = || {
            value
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| RpcError::invalid_params(format!("`{what}` must be an integer")))
        };
        match key.as_str() {
            "beam_width" => live.beam_width = count()?,
            "candidates" => live.candidates = count()?,
            "foot_lock" => {
                live.foot_lock = value
                    .as_bool()
                    .ok_or_else(|| RpcError::invalid_params(format!("`{what}` must be true or false")))?;
            }
            "decision_interval" => live.decision_interval = parse_f32(value, &what)?,
            "transition_cost" => live.transition_cost = parse_f32(value, &what)?,
            "transition_pose_weight" => live.transition_pose_weight = parse_f32(value, &what)?,
            "pose_threshold" => live.pose_threshold = parse_f32(value, &what)?,
            "position_weight" => live.position_weight = parse_f32(value, &what)?,
            "facing_weight" => live.facing_weight = parse_f32(value, &what)?,
            "key_pose_weight" => live.key_pose_weight = parse_f32(value, &what)?,
            "key_pose_lookahead" => live.key_pose_lookahead = parse_f32(value, &what)?,
            "lookahead_weight" => live.lookahead_weight = parse_f32(value, &what)?,
            "blend_time" => live.blend_time = parse_f32(value, &what)?,
            "foot_release" => live.foot_release = parse_f32(value, &what)?,
            "speed_margin" => live.speed_margin = parse_f32(value, &what)?,
            other => return Err(RpcError::invalid_params(format!("unknown setting `{other}`"))),
        }
    }
    *settings = live.into();
    Ok(())
}

/// Handles `editor.seq_track_edit` when `op == "path"`.
///
/// # Errors
///
/// Returns `RpcError` carrying the typed `EditError` code on refusal.
pub fn handle_path_op(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    track_index: usize,
    params: &Value,
) -> Result<Value, RpcError> {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("state");
    let Some(player) = player_of(world, panel) else {
        return Err(rpc(EditError {
            code: "seq_curve_no_player",
            message: "no sequence player exists".into(),
        }));
    };
    let track = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.sequence().tracks.get(track_index).cloned())
        .ok_or_else(|| {
            rpc(EditError {
                code: "seq_track_bad_index",
                message: format!("no track at index {track_index}"),
            })
        })?;
    if !is_synth_source_track(&track) {
        return Err(rpc(EditError {
            code: "seq_path_not_path_track",
            message: format!(
                "track {:?} is not a Vec3 track on {:?} or \"transform.position\"",
                track.name, SYNTH_PATH_PROPERTY
            ),
        }));
    }
    let track_name = track.name.clone();
    let text = |field: &str| params.get(field).and_then(Value::as_str);

    match action {
        "state" => {
            let cfg = world
                .get_resource::<SeqPathAuthoring>()
                .map(|a| a.lane_or_default(player, &track_name))
                .unwrap_or_else(|| PathLaneConfig::for_track(&track_name));
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("state");
            Ok(out)
        }
        "set_speed_profile" => {
            let value = params
                .get("value")
                .ok_or_else(|| RpcError::invalid_params("`value` is required for set_speed_profile"))?;
            let profile = parse_speed_profile(value)?;
            let cfg = set_speed_profile(world, player, &track_name, profile).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("set_speed_profile");
            Ok(out)
        }
        "add_speed_point" => {
            let value = params
                .get("value")
                .ok_or_else(|| RpcError::invalid_params("`value` is required for add_speed_point"))?;
            let point = parse_speed_point(value, "value")?;
            let cfg = add_speed_point(world, player, &track_name, point).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("add_speed_point");
            Ok(out)
        }
        "remove_speed_point" => {
            let index = params
                .get("key")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| RpcError::invalid_params("`key` (knot index) is required"))?;
            let cfg = remove_speed_point(world, player, &track_name, index).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("remove_speed_point");
            Ok(out)
        }
        "set_verb_table" => {
            let value = params
                .get("value")
                .ok_or_else(|| RpcError::invalid_params("`value` is required for set_verb_table"))?;
            let table = parse_verb_table(value)?;
            let cfg = set_verb_table(world, player, &track_name, table).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("set_verb_table");
            Ok(out)
        }
        "set_verb" => {
            let verb = text("name")
                .ok_or_else(|| RpcError::invalid_params("`name` (verb) is required for set_verb"))?
                .to_string();
            let tag = text("payload")
                .ok_or_else(|| RpcError::invalid_params("`payload` (tag) is required for set_verb"))?
                .to_string();
            let default_speed = match params.get("value") {
                None | Some(Value::Null) => None,
                Some(v) => Some(parse_f32(v, "value")?),
            };
            let cfg = set_verb_entry(
                world,
                player,
                &track_name,
                VerbEntry {
                    verb,
                    tag,
                    default_speed,
                },
            )
            .map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("set_verb");
            Ok(out)
        }
        "remove_verb" => {
            let verb = text("name")
                .ok_or_else(|| RpcError::invalid_params("`name` (verb) is required for remove_verb"))?;
            let cfg = remove_verb_entry(world, player, &track_name, verb).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("remove_verb");
            Ok(out)
        }
        "reset_verbs" => {
            let cfg = reset_verb_table(world, player, &track_name).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("reset_verbs");
            Ok(out)
        }
        "add_verb_cue" => {
            let verb = text("name")
                .ok_or_else(|| RpcError::invalid_params("`name` (verb) is required for add_verb_cue"))?;
            let time = match params.get("time") {
                Some(v) if !v.is_null() => parse_f32(v, "time")?,
                _ => {
                    let playhead = world
                        .get::<SequencePlayer>(player)
                        .map_or(0.0, |p| p.time() as f32);
                    let offset = sample_path_track(&track).map(|(_, s)| s).unwrap_or(0.0);
                    (playhead - offset).max(0.0)
                }
            };
            let cfg = add_verb_cue(world, player, &track_name, time, verb).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("add_verb_cue");
            Ok(out)
        }
        "remove_verb_cue" => {
            let index = params
                .get("key")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| RpcError::invalid_params("`key` (cue index) is required"))?;
            let cfg = remove_verb_cue(world, player, &track_name, index).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("remove_verb_cue");
            Ok(out)
        }
        "set_poses" => {
            let value = params
                .get("value")
                .ok_or_else(|| RpcError::invalid_params("`value` is required for set_poses"))?;
            let poses = parse_poses(value)?;
            let cfg = commit_lane_edit(world, player, &track_name, "Edit path key poses", |cfg| {
                cfg.asset.poses = poses;
                Ok(())
            })
            .map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("set_poses");
            Ok(out)
        }
        "set_config" => {
            let database = text("asset").map(str::to_string);
            let name = text("name").map(str::to_string);
            let output_path = text("payload").map(str::to_string);
            let patch = params.get("value").filter(|v| !v.is_null()).cloned();
            if let Some(ref v) = patch
                && !v.is_object()
            {
                return Err(RpcError::invalid_params(
                    "`value` must be an object { seed?, constraint_path?, verb_table_path?, settings? }",
                ));
            }
            // Validate JSON patch fields up front so syntax errors surface as invalid_params.
            let mut parsed_seed: Option<u64> = None;
            let mut parsed_constraint: Option<String> = None;
            let mut parsed_verb_path: Option<String> = None;
            let mut settings_map: Option<serde_json::Map<String, Value>> = None;
            if let Some(Value::Object(map)) = patch {
                if let Some(seed_v) = map.get("seed").filter(|v| !v.is_null()) {
                    parsed_seed =
                        Some(seed_v.as_u64().ok_or_else(|| {
                            RpcError::invalid_params("`value.seed` must be an integer >= 0")
                        })?);
                }
                if let Some(cp) = map.get("constraint_path").and_then(Value::as_str) {
                    parsed_constraint = Some(cp.to_string());
                }
                if let Some(vp) = map.get("verb_table_path").and_then(Value::as_str) {
                    parsed_verb_path = Some(vp.to_string());
                }
                if let Some(sv) = map.get("settings").filter(|v| !v.is_null()) {
                    settings_map = Some(
                        sv.as_object()
                            .cloned()
                            .ok_or_else(|| RpcError::invalid_params("`value.settings` must be an object"))?,
                    );
                }
            }
            let current = world
                .get_resource::<SeqPathAuthoring>()
                .map(|a| a.lane_or_default(player, &track_name))
                .unwrap_or_else(|| PathLaneConfig::for_track(&track_name));
            let mut patched_settings = current.asset.settings;
            if let Some(map) = settings_map {
                apply_settings_patch(&mut patched_settings, &map)?;
            }
            let cfg = commit_lane_edit(world, player, &track_name, "Configure path synthesis", |cfg| {
                if let Some(db) = database {
                    cfg.asset.database = db;
                }
                if let Some(n) = name {
                    cfg.asset.name = n;
                }
                if let Some(o) = output_path {
                    cfg.output_path = o;
                }
                if let Some(s) = parsed_seed {
                    cfg.asset.seed = s;
                }
                if let Some(cp) = parsed_constraint {
                    cfg.constraint_path = cp;
                }
                if let Some(vp) = parsed_verb_path {
                    cfg.verb_table_path = vp;
                }
                cfg.asset.settings = patched_settings;
                Ok(())
            })
            .map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("set_config");
            Ok(out)
        }
        "save_constraint" => {
            let (rel, bytes) =
                save_constraint_asset(world, player, track_index, text("asset")).map_err(rpc)?;
            let cfg = world
                .get_resource::<SeqPathAuthoring>()
                .map(|a| a.lane_or_default(player, &track_name))
                .unwrap_or_else(|| PathLaneConfig::for_track(&track_name));
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("save_constraint");
            out["path"] = json!(rel);
            out["bytes"] = json!(bytes);
            Ok(out)
        }
        "load_constraint" => {
            let asset_path = text("asset")
                .ok_or_else(|| RpcError::invalid_params("`asset` (.synth.ron path) is required"))?;
            let apply_path = params.get("on").and_then(Value::as_bool).unwrap_or(true);
            let cfg =
                load_constraint_asset(world, player, track_index, asset_path, apply_path).map_err(rpc)?;
            let updated_track = world
                .get::<SequencePlayer>(player)
                .and_then(|p| p.sequence().tracks.get(track_index).cloned())
                .unwrap_or(track);
            let mut out = lane_state_json(world, player, &updated_track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("load_constraint");
            Ok(out)
        }
        "save_verb_table" => {
            let (rel, bytes) =
                save_verb_table_file(world, player, &track_name, text("asset")).map_err(rpc)?;
            Ok(json!({
                "applied": true,
                "action": "save_verb_table",
                "track": track_name,
                "path": rel,
                "bytes": bytes,
            }))
        }
        "load_verb_table" => {
            let asset_path = text("asset")
                .ok_or_else(|| RpcError::invalid_params("`asset` (.ron verb table path) is required"))?;
            let cfg = load_verb_table_file(world, player, &track_name, asset_path).map_err(rpc)?;
            let mut out = lane_state_json(world, player, &track, &cfg);
            out["applied"] = json!(true);
            out["action"] = json!("load_verb_table");
            Ok(out)
        }
        "preview" => run_synthesis(world, player, track_index, false, None, false).map_err(rpc),
        "synthesize" => {
            let place = params.get("on").and_then(Value::as_bool).unwrap_or(false);
            run_synthesis(world, player, track_index, true, text("payload"), place).map_err(rpc)
        }
        other => Err(rpc(EditError {
            code: "seq_path_bad_action",
            message: format!(
                "unknown path action `{other}` (state, set_speed_profile, add_speed_point, \
                 remove_speed_point, set_verb_table, set_verb, remove_verb, reset_verbs, \
                 add_verb_cue, remove_verb_cue, set_poses, set_config, save_constraint, \
                 load_constraint, save_verb_table, load_verb_table, preview, synthesize)"
            ),
        })),
    }
}

// ---- Timeline lane overlay & authoring section UI ----

/// Draws the path-track lane ribbon, speed-profile sparkline, and verb-cue markers inside one
/// dope-sheet row of the sequencer timeline.
pub fn draw_lane_overlay(
    painter: &egui::Painter,
    rect: egui::Rect,
    left: f32,
    view: &super::TimeView,
    track: &Track,
    cfg: &PathLaneConfig,
    db_top_speed: Option<f32>,
) {
    let Channel::Vec3(keys) = &track.keys else {
        return;
    };
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return;
    };
    let start = first.time;
    let end = last.time;
    if end <= start {
        return;
    }
    let x0 = view.x(left, start).max(left);
    let x1 = view.x(left, end).min(rect.right());
    if x1 <= x0 {
        return;
    }
    let tokens = crate::theme::ui_tokens(painter.ctx());
    let ribbon = egui::Rect::from_x_y_ranges(x0..=x1, rect.shrink2(egui::vec2(0.0, 2.0)).y_range());
    let limit = db_top_speed.map(|s| s * (1.0 + cfg.asset.settings.speed_margin));
    let over_limit = limit.is_some_and(|cap| {
        cfg.asset
            .speed_profile
            .points
            .iter()
            .any(|p| p.speed > cap + 1e-4)
    });
    let fill = if over_limit {
        tokens.warn.gamma_multiply(0.28)
    } else {
        tokens.accents.active.gamma_multiply(0.22)
    };
    painter.rect_filled(ribbon, 2.0, fill);
    painter.rect_stroke(
        ribbon,
        2.0,
        egui::Stroke::new(
            1.0,
            if over_limit {
                tokens.warn
            } else {
                tokens.accents.active.gamma_multiply(0.6)
            },
        ),
        egui::StrokeKind::Inside,
    );

    // Speed-profile sparkline across the path span.
    if !cfg.asset.speed_profile.points.is_empty() {
        let max_v = cfg
            .asset
            .speed_profile
            .points
            .iter()
            .map(|p| p.speed)
            .fold(1.0f32, f32::max);
        let span = end - start;
        let pts: Vec<egui::Pos2> = cfg
            .asset
            .speed_profile
            .points
            .iter()
            .map(|p| {
                let x = view
                    .x(left, start + p.progress * span)
                    .clamp(ribbon.left(), ribbon.right());
                let frac = (p.speed / max_v).clamp(0.0, 1.0);
                let y = ribbon.bottom() - 2.0 - frac * (ribbon.height() - 4.0).max(1.0);
                egui::pos2(x, y)
            })
            .collect();
        if pts.len() >= 2 {
            painter.add(egui::Shape::line(
                pts,
                egui::Stroke::new(
                    1.5,
                    if over_limit {
                        tokens.warn
                    } else {
                        tokens.accents.select
                    },
                ),
            ));
        }
    }

    // Verb cue ticks along the path lane.
    for cue in &cfg.asset.verbs {
        let cx = view.x(left, start + cue.time);
        if cx < ribbon.left() || cx > ribbon.right() {
            continue;
        }
        painter.line_segment(
            [egui::pos2(cx, ribbon.top()), egui::pos2(cx, ribbon.bottom())],
            egui::Stroke::new(1.5, tokens.accents.select),
        );
        painter.text(
            egui::pos2(cx + 2.0, ribbon.center().y),
            egui::Align2::LEFT_CENTER,
            &cue.verb,
            egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
            tokens.accents.select,
        );
    }
}

/// Top clip speed of `database_path` when loaded in `MotionDatabases`.
#[must_use]
pub fn loaded_top_speed(world: &World, database_path: &str) -> Option<f32> {
    let db = world.get_resource::<MotionDatabases>()?.get(database_path)?;
    Some(
        db.database
            .clip_speeds()
            .iter()
            .copied()
            .filter(|s| s.is_finite())
            .fold(0.0f32, f32::max),
    )
}

fn with_authoring<T>(
    authoring: &mut SeqPathAuthoring,
    world: &mut World,
    err: &mut Option<EditError>,
    f: impl FnOnce(&mut World) -> Result<T, EditError>,
) {
    world.insert_resource(std::mem::take(authoring));
    if let Err(e) = f(world) {
        *err = Some(e);
    }
    *authoring = world.remove_resource::<SeqPathAuthoring>().unwrap_or_default();
}

/// Draws the collapsible **Path synthesis** authoring section beneath the sequencer timeline.
pub fn draw_section(
    ui: &mut egui::Ui,
    panel: &mut SeqCurvePanel,
    timeline: &mut super::SeqTimeline,
    world: &mut World,
    player: Entity,
    sequence: &Sequence,
    playhead: f32,
) {
    let selected_path_track = sequence
        .tracks
        .get(panel.track)
        .filter(|t| is_synth_source_track(t))
        .map(|t| (panel.track, t.name.clone()))
        .or_else(|| {
            sequence
                .tracks
                .iter()
                .enumerate()
                .find(|(_, t)| is_path_track(t))
                .map(|(i, t)| (i, t.name.clone()))
        });

    egui::CollapsingHeader::new(tr!("ed-seq-timeline-path-section-title", "Path synthesis"))
        .id_salt(("seq_path_synthesis", player))
        .default_open(selected_path_track.is_some())
        .show(ui, |ui| {
            let mut authoring = world.remove_resource::<SeqPathAuthoring>().unwrap_or_default();
            let mut err: Option<EditError> = None;

            // Add path track row.
            ui.horizontal(|ui| {
                ui.label(tr!("ed-seq-timeline-path-new-track", "Path track"));
                ui.add(
                    crate::controls::floor_singleline(ui, &mut authoring.ui.new_track_name)
                        .hint_text(tr!("ed-seq-timeline-path-track-name-hint", "track name"))
                        .desired_width(100.0),
                );
                ui.add(
                    crate::controls::floor_singleline(ui, &mut authoring.ui.new_track_binding)
                        .hint_text(tr!("ed-seq-timeline-path-binding-hint", "binding"))
                        .desired_width(80.0),
                );
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_ADD_TRACK).clicked()
                {
                    let name = authoring.ui.new_track_name.clone();
                    let binding = authoring.ui.new_track_binding.clone();
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        add_path_track(
                            world,
                            panel,
                            NewPathTrack {
                                name: &name,
                                binding: &binding,
                                start_time: playhead,
                                end_time: playhead + 4.0,
                                end_pos: [0.0, 0.0, 6.0],
                                at: None,
                            },
                        )
                    });
                }
            });

            let Some((track_idx, track_name)) = selected_path_track else {
                ui.weak(tr!(
                    "ed-seq-timeline-path-no-lane",
                    "Add a path track to configure speed profiles, verbs and saved constraints."
                ));
                if let Some(e) = err {
                    timeline.error = Some(e.message);
                }
                world.insert_resource(authoring);
                return;
            };

            let cfg = authoring.lane_or_default(player, &track_name);
            let field = |name: &str| egui::Id::new(("seq_path_text", player, track_name.as_str(), name));

            ui.horizontal(|ui| {
                ui.label(tr!("ed-seq-timeline-path-database", "Database"));
                let (db_text, db_done) =
                    super::draft_text(ui, field("database"), &cfg.asset.database, |ui, text| {
                        ui.add(
                            crate::controls::floor_singleline(ui, text)
                                .hint_text(tr!(
                                    "ed-seq-timeline-path-database-hint",
                                    "anim/hero.motiondb.ron"
                                ))
                                .desired_width(180.0),
                        )
                    });
                ui.label(tr!("ed-seq-timeline-path-clip-name", "Clip"));
                let (clip_name, name_done) =
                    super::draft_text(ui, field("clip"), &cfg.asset.name, |ui, text| {
                        ui.add(
                            crate::controls::floor_singleline(ui, text)
                                .hint_text(tr!("ed-seq-timeline-path-clip-name-hint", "synth"))
                                .desired_width(100.0),
                        )
                    });
                if db_done || name_done {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        commit_lane_edit(world, player, &track_name, "Configure path synthesis", |c| {
                            c.asset.database = db_text.clone();
                            c.asset.name = clip_name.clone();
                            Ok(())
                        })
                    });
                }
            });

            // Saved constraint asset row.
            ui.horizontal(|ui| {
                ui.label(tr!("ed-seq-timeline-path-constraint-file", "Constraint asset"));
                let (constraint_path, done) =
                    super::draft_text(ui, field("constraint"), &cfg.constraint_path, |ui, text| {
                        ui.add(
                            crate::controls::floor_singleline(ui, text)
                                .hint_text(tr!(
                                    "ed-seq-timeline-path-constraint-hint",
                                    "anim/synth/path.synth.ron"
                                ))
                                .desired_width(180.0),
                        )
                    });
                if done {
                    authoring
                        .lanes
                        .entry((player, track_name.clone()))
                        .or_insert_with(|| cfg.clone())
                        .constraint_path = constraint_path.clone();
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_SAVE_CONSTRAINT)
                    .clicked()
                {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        save_constraint_asset(world, player, track_idx, Some(&constraint_path))
                    });
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_LOAD_CONSTRAINT)
                    .clicked()
                {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        load_constraint_asset(world, player, track_idx, &constraint_path, true)
                    });
                }
            });

            // Speed profile controls.
            let cfg_now = authoring.lane_or_default(player, &track_name);
            ui.horizontal(|ui| {
                ui.label(tr!(
                    "ed-seq-timeline-path-speed-profile",
                    "Speed profile ({ $count })",
                    count = cfg_now.asset.speed_profile.points.len()
                ));
                ui.add(
                    egui::DragValue::new(&mut authoring.ui.speed_progress)
                        .speed(0.02)
                        .range(0.0..=1.0),
                );
                ui.add(
                    egui::DragValue::new(&mut authoring.ui.speed_value)
                        .speed(0.1)
                        .range(0.05..=25.0)
                        .suffix(" m/s"),
                );
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_SPEED_ADD).clicked()
                {
                    let pt = SpeedPoint {
                        progress: authoring.ui.speed_progress,
                        speed: authoring.ui.speed_value,
                    };
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        add_speed_point(world, player, &track_name, pt)
                    });
                }
                let has_knots = !cfg_now.asset.speed_profile.points.is_empty();
                if crate::agent_parity::action_enabled(
                    ui,
                    has_knots,
                    &crate::agent_parity::SEQ_PATH_SPEED_REMOVE,
                    None,
                )
                .clicked()
                {
                    let last = cfg_now.asset.speed_profile.points.len().saturating_sub(1);
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        remove_speed_point(world, player, &track_name, last)
                    });
                }
                if crate::agent_parity::action_enabled(
                    ui,
                    has_knots,
                    &crate::agent_parity::SEQ_PATH_SPEED_CLEAR,
                    None,
                )
                .clicked()
                {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        set_speed_profile(world, player, &track_name, SpeedProfile::default())
                    });
                }
            });

            // Typed verb table & verb cues controls.
            let cfg_now = authoring.lane_or_default(player, &track_name);
            ui.horizontal(|ui| {
                ui.label(tr!(
                    "ed-seq-timeline-path-verb-table",
                    "Verb table ({ $count })",
                    count = cfg_now.asset.verb_table.entries.len()
                ));
                ui.add(
                    crate::controls::floor_singleline(ui, &mut authoring.ui.verb_name)
                        .hint_text(tr!("ed-seq-timeline-path-verb-hint", "verb"))
                        .desired_width(70.0),
                );
                ui.add(
                    crate::controls::floor_singleline(ui, &mut authoring.ui.verb_tag)
                        .hint_text(tr!("ed-seq-timeline-path-tag-hint", "tag"))
                        .desired_width(70.0),
                );
                ui.add(
                    egui::DragValue::new(&mut authoring.ui.verb_speed)
                        .speed(0.1)
                        .range(0.0..=25.0)
                        .suffix(" m/s"),
                );
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_VERB_SET).clicked() {
                    let entry = VerbEntry {
                        verb: authoring.ui.verb_name.trim().to_string(),
                        tag: authoring.ui.verb_tag.trim().to_string(),
                        default_speed: Some(authoring.ui.verb_speed),
                    };
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        set_verb_entry(world, player, &track_name, entry)
                    });
                }
                if crate::agent_parity::action_enabled(
                    ui,
                    !authoring.ui.verb_name.trim().is_empty(),
                    &crate::agent_parity::SEQ_PATH_VERB_REMOVE,
                    None,
                )
                .clicked()
                {
                    let verb = authoring.ui.verb_name.clone();
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        remove_verb_entry(world, player, &track_name, &verb)
                    });
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_VERB_RESET).clicked()
                {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        reset_verb_table(world, player, &track_name)
                    });
                }
            });

            // Verb cue row & runtime synthesis triggers.
            let cfg_now = authoring.lane_or_default(player, &track_name);
            ui.horizontal(|ui| {
                ui.label(tr!(
                    "ed-seq-timeline-path-verb-cues",
                    "Verb cues ({ $count })",
                    count = cfg_now.asset.verbs.len()
                ));
                ui.add(
                    crate::controls::floor_singleline(ui, &mut authoring.ui.cue_verb)
                        .hint_text(tr!("ed-seq-timeline-path-cue-verb-hint", "crouch"))
                        .desired_width(80.0),
                );
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_CUE_ADD).clicked() {
                    let verb = authoring.ui.cue_verb.clone();
                    let offset = sequence
                        .tracks
                        .get(track_idx)
                        .and_then(|t| sample_path_track(t).ok())
                        .map_or(0.0, |(_, s)| s);
                    let cue_time = (playhead - offset).max(0.0);
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        add_verb_cue(world, player, &track_name, cue_time, &verb)
                    });
                }
                if crate::agent_parity::action_enabled(
                    ui,
                    !cfg_now.asset.verbs.is_empty(),
                    &crate::agent_parity::SEQ_PATH_CUE_REMOVE,
                    None,
                )
                .clicked()
                {
                    let last = cfg_now.asset.verbs.len().saturating_sub(1);
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        remove_verb_cue(world, player, &track_name, last)
                    });
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_PREVIEW).clicked() {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        run_synthesis(world, player, track_idx, false, None, false)
                    });
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::SEQ_PATH_SYNTHESIZE).clicked()
                {
                    with_authoring(&mut authoring, world, &mut err, |world| {
                        run_synthesis(world, player, track_idx, true, None, true)
                    });
                }
            });

            if let Some(last) = authoring.last_reports.get(&(player, track_name)) {
                ui.weak(tr!(
                    "ed-seq-timeline-path-last-report",
                    "Last synthesis: { $duration } s, path error { $err } m, skate { $skate } cm",
                    duration = format!("{:.2}", last.report.duration),
                    err = format!("{:.3}", last.report.max_path_error),
                    skate = format!("{:.2}", last.report.foot_skate_mean_cm),
                ));
            }

            if let Some(e) = err {
                timeline.error = Some(e.message);
            }
            world.insert_resource(authoring);
        });
}
