// SPDX-License-Identifier: MPL-2.0
//! Phase-B motion synthesis authoring data: speed profiles, typed verb tables, and saved
//! constraint assets (`.synth.ron`, ADR-15747).
//!
//! These types compile into a [`SynthRequest`] for [`synthesize`] without altering the core
//! search or post-processing pipeline:
//!
//! - [`SpeedProfile`] re-times a ground polyline by piecewise-linear speed knots over normalized
//!   arc length (`0..=1`), inserting intermediate path points at interior profile knots so segment
//!   speeds match the profile directly and infeasible speeds are refused by [`synthesize`].
//! - [`VerbTable`] maps canonical authoring verbs (`walk`, `run`, `crouch`, `turn`, or
//!   project-edited entries) to motion-database tags and optional speed hints. Timed [`VerbCue`]
//!   entries compile into [`KeyPoseTarget::Tag`] poses.
//! - [`SynthConstraintAsset`] round-trips the full synthesis authoring state as versioned RON
//!   (`.synth.ron`, [`SYNTH_CONSTRAINT_FORMAT_VERSION`]).

use std::collections::BTreeSet;

use regia_core::math::Vec2;
use serde::{Deserialize, Serialize};

use super::{
    KeyPose, KeyPoseTarget, PathPoint, SYNTH_MAX_DURATION, SYNTH_MAX_KEY_POSES, SYNTH_MAX_PATH_POINTS,
    SynthError, SynthRequest, SynthResult, SynthSettings, SynthSource, check_path, check_settings,
    synthesize,
};

/// Current format version for saved `.synth.ron` constraint assets.
pub const SYNTH_CONSTRAINT_FORMAT_VERSION: u32 = 1;
/// Current format version for standalone `.verbs.ron` verb-table files.
pub const VERB_TABLE_FORMAT_VERSION: u32 = 1;
/// Maximum number of knots in a [`SpeedProfile`].
pub const SYNTH_MAX_SPEED_POINTS: usize = 256;
/// Maximum number of entries in a [`VerbTable`].
pub const SYNTH_MAX_VERBS: usize = 256;
/// Lowest positive speed accepted in a [`SpeedProfile`], meters per second.
pub const SYNTH_MIN_SPEED: f32 = 1e-3;
/// Highest speed accepted in a [`SpeedProfile`] or [`VerbEntry::default_speed`], meters per second.
pub const SYNTH_MAX_SPEED: f32 = 100.0;
/// Longest clip or asset name accepted in [`SynthConstraintAsset`].
pub const SYNTH_MAX_NAME: usize = 128;

const fn default_constraint_version() -> u32 {
    SYNTH_CONSTRAINT_FORMAT_VERSION
}

const fn default_verb_table_version() -> u32 {
    VERB_TABLE_FORMAT_VERSION
}

/// Errors returned while validating, serializing, loading, or compiling synthesis authoring assets.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ConstraintError {
    /// A `.synth.ron` or `.verbs.ron` file declares a format version this build does not support.
    #[error("unsupported format version {found} (supported: {supported})")]
    UnsupportedVersion {
        /// Version read from the file.
        found: u32,
        /// Version supported by this runtime.
        supported: u32,
    },
    /// RON parsing or serialization failed.
    #[error("cannot parse synthesis constraint data: {0}")]
    Parse(String),
    /// A constraint asset field failed validation.
    #[error("invalid synthesis constraint asset: {0}")]
    Invalid(String),
    /// A [`SpeedProfile`] has invalid progress ordering, speed bounds, or retimed limits.
    #[error("invalid speed profile: {0}")]
    BadSpeedProfile(String),
    /// A [`VerbTable`] contains invalid, empty, or duplicate verb entries.
    #[error("invalid verb table: {0}")]
    BadVerbTable(String),
    /// A [`VerbCue`] names a verb not present in the active [`VerbTable`].
    #[error("verb cue {index}: unknown verb {verb:?}")]
    UnknownVerb {
        /// Zero-based cue index.
        index: usize,
        /// Unrecognized verb name.
        verb: String,
    },
    /// Underlying [`synthesize`] refusal or runtime error.
    #[error(transparent)]
    Synth(#[from] SynthError),
}

impl ConstraintError {
    /// Stable lowercase ASCII reason code for agent protocol and editor diagnostics.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedVersion { .. } => "synth_constraint_version",
            Self::Parse(_) => "synth_constraint_parse",
            Self::Invalid(_) => "synth_constraint_invalid",
            Self::BadSpeedProfile(_) => "synth_bad_speed_profile",
            Self::BadVerbTable(_) => "synth_bad_verb_table",
            Self::UnknownVerb { .. } => "synth_unknown_verb",
            Self::Synth(err) => err.code(),
        }
    }
}

/// One knot of a [`SpeedProfile`]: normalized path distance (`0..=1`) and target speed (m/s).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedPoint {
    /// Normalized arc-length progress along the path (`0.0` = start, `1.0` = end).
    pub progress: f32,
    /// Target ground speed in meters per second (`SYNTH_MIN_SPEED..=SYNTH_MAX_SPEED`).
    pub speed: f32,
}

/// Piecewise-linear speed profile over normalized path distance (`0..=1`).
///
/// An empty profile leaves existing path point timestamps unchanged. A non-empty profile re-times
/// the polyline by integrating `dt = ds / mean_speed` over every sub-segment split at interior
/// profile knots.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedProfile {
    /// Speed knots in strictly increasing [`SpeedPoint::progress`] order.
    #[serde(default)]
    pub points: Vec<SpeedPoint>,
}

impl SpeedProfile {
    /// Validates knot count, finite values, strict progress ordering, and speed bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError::BadSpeedProfile`] on any invalid knot.
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.points.len() > SYNTH_MAX_SPEED_POINTS {
            return Err(ConstraintError::BadSpeedProfile(format!(
                "speed profile has {} points; at most {SYNTH_MAX_SPEED_POINTS}",
                self.points.len()
            )));
        }
        for (index, point) in self.points.iter().enumerate() {
            if !point.progress.is_finite() || !(0.0..=1.0).contains(&point.progress) {
                return Err(ConstraintError::BadSpeedProfile(format!(
                    "point {index}: progress {} must be finite in 0..=1",
                    point.progress
                )));
            }
            if !point.speed.is_finite() || !(SYNTH_MIN_SPEED..=SYNTH_MAX_SPEED).contains(&point.speed) {
                return Err(ConstraintError::BadSpeedProfile(format!(
                    "point {index}: speed {} must be finite in {SYNTH_MIN_SPEED}..={SYNTH_MAX_SPEED}",
                    point.speed
                )));
            }
            if index > 0 && point.progress <= self.points[index - 1].progress {
                return Err(ConstraintError::BadSpeedProfile(format!(
                    "point {index}: progress {} must strictly increase after {}",
                    point.progress,
                    self.points[index - 1].progress
                )));
            }
        }
        Ok(())
    }

    /// Evaluates the speed profile at normalized progress `progress`, clamped to the endpoints.
    /// Returns `None` when the profile is empty.
    #[must_use]
    pub fn sample(&self, progress: f32) -> Option<f32> {
        let first = self.points.first()?;
        let last = self.points.last()?;
        if !progress.is_finite() || progress <= first.progress {
            return Some(first.speed);
        }
        if progress >= last.progress {
            return Some(last.speed);
        }
        let idx = self.points.partition_point(|p| p.progress <= progress).max(1) - 1;
        let a = self.points[idx];
        let b = self.points[(idx + 1).min(self.points.len() - 1)];
        let span = b.progress - a.progress;
        let u = if span > 0.0 {
            ((progress - a.progress) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some(a.speed * (1.0 - u) + b.speed * u)
    }

    /// Re-times `path` according to this speed profile.
    ///
    /// When the profile is empty, returns a validated clone of `path`. When non-empty, computes
    /// cumulative ground arc length, splits segments at interior profile knots, and integrates
    /// `dt = ds / ((v_a + v_b) / 2)` deterministically in `f64`. Stationary paths retain their
    /// original timestamps.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError::BadSpeedProfile`] if the profile is invalid or the retimed path
    /// exceeds [`SYNTH_MAX_DURATION`] or [`SYNTH_MAX_PATH_POINTS`], or [`ConstraintError::Synth`]
    /// if `path` itself fails path validation.
    pub fn retime_path(&self, path: &[PathPoint]) -> Result<Vec<PathPoint>, ConstraintError> {
        self.validate()?;
        check_path(path)?;
        if self.points.is_empty() {
            return Ok(path.to_vec());
        }

        let mut cum_s = Vec::with_capacity(path.len());
        cum_s.push(0.0f64);
        for pair in path.windows(2) {
            let dx = f64::from(pair[1].position.x) - f64::from(pair[0].position.x);
            let dz = f64::from(pair[1].position.y) - f64::from(pair[0].position.y);
            let seg = (dx * dx + dz * dz).sqrt();
            let prev = cum_s.last().copied().unwrap_or(0.0);
            cum_s.push(prev + seg);
        }
        let total_len = cum_s.last().copied().unwrap_or(0.0);
        if total_len <= 1e-6 {
            return Ok(path.to_vec());
        }

        let mut out = Vec::with_capacity(path.len() + self.points.len());
        out.push(PathPoint {
            time: 0.0,
            position: path[0].position,
            facing: path[0].facing,
        });
        let mut elapsed = 0.0f64;

        for i in 0..path.len() - 1 {
            let p0 = path[i];
            let p1 = path[i + 1];
            let seg_len = cum_s[i + 1] - cum_s[i];
            if seg_len <= 1e-6 {
                let hold = f64::from((p1.time - p0.time).max(1e-3));
                elapsed += hold;
                out.push(PathPoint {
                    time: elapsed as f32,
                    position: p1.position,
                    facing: p1.facing,
                });
                continue;
            }
            let u0 = cum_s[i] / total_len;
            let u1 = cum_s[i + 1] / total_len;
            let mut splits = Vec::with_capacity(self.points.len() + 2);
            splits.push(u0);
            for knot in &self.points {
                let u = f64::from(knot.progress);
                if u > u0 + 1e-6 && u < u1 - 1e-6 {
                    splits.push(u);
                }
            }
            splits.push(u1);

            let span_u = u1 - u0;
            for pair in splits.windows(2) {
                let (ua, ub) = (pair[0], pair[1]);
                let ds = seg_len * ((ub - ua) / span_u);
                let va = f64::from(self.sample(ua as f32).unwrap_or(1.0));
                let vb = f64::from(self.sample(ub as f32).unwrap_or(1.0));
                let mean_v = 0.5 * (va + vb);
                let dt = ds / mean_v;
                elapsed += dt;
                let frac = ((ub - u0) / span_u).clamp(0.0, 1.0) as f32;
                let at_end = (ub - u1).abs() <= 1e-9;
                let pos = if at_end {
                    p1.position
                } else {
                    p0.position.lerp(p1.position, frac)
                };
                out.push(PathPoint {
                    time: elapsed as f32,
                    position: pos,
                    facing: if at_end { p1.facing } else { None },
                });
            }
        }

        if out.len() > SYNTH_MAX_PATH_POINTS {
            return Err(ConstraintError::BadSpeedProfile(format!(
                "retimed path has {} points; at most {SYNTH_MAX_PATH_POINTS}",
                out.len()
            )));
        }
        if !elapsed.is_finite() || elapsed > f64::from(SYNTH_MAX_DURATION) {
            return Err(ConstraintError::BadSpeedProfile(format!(
                "retimed path duration {elapsed:.3} s exceeds {SYNTH_MAX_DURATION} s"
            )));
        }
        // Ensure strictly increasing f32 times after rounding from f64 accumulation.
        for i in 1..out.len() {
            if out[i].time <= out[i - 1].time {
                return Err(ConstraintError::BadSpeedProfile(format!(
                    "retimed point {i} collapsed onto the previous timestamp"
                )));
            }
        }
        Ok(out)
    }
}

/// Computes ground speed (m/s) for each consecutive segment of `path`.
#[must_use]
pub fn segment_speeds(path: &[PathPoint]) -> Vec<f32> {
    path.windows(2)
        .map(|w| {
            let dt = w[1].time - w[0].time;
            if dt.is_finite() && dt > 0.0 {
                w[0].position.distance(w[1].position) / dt
            } else {
                0.0
            }
        })
        .collect()
}

/// One typed entry in a [`VerbTable`] mapping an authoring verb to a motion-database tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerbEntry {
    /// Canonical lowercase ASCII verb identifier (`a-z`, `0-9`, `_`, `-`; 1..=64 chars).
    pub verb: String,
    /// Motion-database tag name that satisfies this verb.
    pub tag: String,
    /// Optional default speed hint in meters per second (`0.0..=SYNTH_MAX_SPEED`).
    #[serde(default)]
    pub default_speed: Option<f32>,
}

/// Project-editable typed verb table mapping authoring verbs to motion-database tags.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerbTable {
    /// Format version (`VERB_TABLE_FORMAT_VERSION`).
    #[serde(default = "default_verb_table_version")]
    pub version: u32,
    /// Ordered list of unique verb entries.
    #[serde(default)]
    pub entries: Vec<VerbEntry>,
}

impl Default for VerbTable {
    fn default() -> Self {
        Self {
            version: VERB_TABLE_FORMAT_VERSION,
            entries: vec![
                VerbEntry {
                    verb: "walk".into(),
                    tag: "walk".into(),
                    default_speed: Some(1.5),
                },
                VerbEntry {
                    verb: "run".into(),
                    tag: "run".into(),
                    default_speed: Some(4.0),
                },
                VerbEntry {
                    verb: "crouch".into(),
                    tag: "crouch".into(),
                    default_speed: Some(1.0),
                },
                VerbEntry {
                    verb: "turn".into(),
                    tag: "turn".into(),
                    default_speed: Some(1.5),
                },
            ],
        }
    }
}

fn valid_verb_id(verb: &str) -> bool {
    !verb.is_empty()
        && verb.len() <= 64
        && verb
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_tag_id(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 64 && tag.bytes().all(|b| b.is_ascii_graphic())
}

fn validate_verb_entry(entry: &VerbEntry) -> Result<(), ConstraintError> {
    if !valid_verb_id(&entry.verb) {
        return Err(ConstraintError::BadVerbTable(format!(
            "verb {:?} must be 1..=64 lowercase ASCII letters, digits, '_' or '-'",
            entry.verb
        )));
    }
    if !valid_tag_id(&entry.tag) {
        return Err(ConstraintError::BadVerbTable(format!(
            "verb {:?}: tag {:?} must be 1..=64 printable ASCII characters without spaces",
            entry.verb, entry.tag
        )));
    }
    if let Some(speed) = entry.default_speed
        && (!speed.is_finite() || !(0.0..=SYNTH_MAX_SPEED).contains(&speed))
    {
        return Err(ConstraintError::BadVerbTable(format!(
            "verb {:?}: default_speed {speed} must be finite in 0..={SYNTH_MAX_SPEED}",
            entry.verb
        )));
    }
    Ok(())
}

impl VerbTable {
    /// Creates an empty verb table at [`VERB_TABLE_FORMAT_VERSION`].
    #[must_use]
    pub fn empty() -> Self {
        Self {
            version: VERB_TABLE_FORMAT_VERSION,
            entries: Vec::new(),
        }
    }

    /// Validates version, entry count, identifiers, uniqueness, and speed hints.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError::UnsupportedVersion`] or [`ConstraintError::BadVerbTable`].
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.version != VERB_TABLE_FORMAT_VERSION {
            return Err(ConstraintError::UnsupportedVersion {
                found: self.version,
                supported: VERB_TABLE_FORMAT_VERSION,
            });
        }
        if self.entries.len() > SYNTH_MAX_VERBS {
            return Err(ConstraintError::BadVerbTable(format!(
                "verb table has {} entries; at most {SYNTH_MAX_VERBS}",
                self.entries.len()
            )));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.entries {
            validate_verb_entry(entry)?;
            if !seen.insert(entry.verb.as_str()) {
                return Err(ConstraintError::BadVerbTable(format!(
                    "duplicate verb {:?}",
                    entry.verb
                )));
            }
        }
        Ok(())
    }

    /// Looks up a verb by canonical name (trimmed, ASCII case-insensitive).
    #[must_use]
    pub fn resolve(&self, verb: &str) -> Option<&VerbEntry> {
        let key = verb.trim();
        self.entries.iter().find(|e| e.verb.eq_ignore_ascii_case(key))
    }

    /// Validates and inserts or updates an entry. Returns `true` when inserted, `false` when updated.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError::BadVerbTable`] on invalid fields or capacity overflow.
    pub fn set_entry(&mut self, entry: VerbEntry) -> Result<bool, ConstraintError> {
        validate_verb_entry(&entry)?;
        if let Some(existing) = self.entries.iter_mut().find(|e| e.verb == entry.verb) {
            *existing = entry;
            return Ok(false);
        }
        if self.entries.len() >= SYNTH_MAX_VERBS {
            return Err(ConstraintError::BadVerbTable(format!(
                "verb table cannot exceed {SYNTH_MAX_VERBS} entries"
            )));
        }
        self.entries.push(entry);
        Ok(true)
    }

    /// Removes the entry matching `verb`. Returns `true` if an entry was removed.
    pub fn remove_verb(&mut self, verb: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| !e.verb.eq_ignore_ascii_case(verb.trim()));
        self.entries.len() != before
    }

    /// Serializes this validated verb table as deterministic pretty RON.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError`] on validation or serialization failure.
    pub fn to_ron(&self) -> Result<String, ConstraintError> {
        self.validate()?;
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| ConstraintError::Parse(e.to_string()))
    }

    /// Parses and validates a standalone `.verbs.ron` verb-table document.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError::UnsupportedVersion`], [`ConstraintError::Parse`], or
    /// [`ConstraintError::BadVerbTable`].
    pub fn from_ron(text: &str) -> Result<Self, ConstraintError> {
        if let Ok(header) = ron::from_str::<VersionHeader>(text)
            && header.version != VERB_TABLE_FORMAT_VERSION
        {
            return Err(ConstraintError::UnsupportedVersion {
                found: header.version,
                supported: VERB_TABLE_FORMAT_VERSION,
            });
        }
        let table: Self = ron::from_str(text).map_err(|e| ConstraintError::Parse(e.to_string()))?;
        table.validate()?;
        Ok(table)
    }
}

/// A timed verb cue authored on a path track, resolved through a [`VerbTable`] into a tag pose.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerbCue {
    /// Seconds from the clip start (within the retimed path duration).
    pub time: f32,
    /// Verb name looked up in the active [`VerbTable`].
    pub verb: String,
}

/// Serializable representation of [`PathPoint`] for `.synth.ron` constraint assets.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPathPoint {
    /// Seconds from clip start.
    pub time: f32,
    /// Ground position `[x, z]` in meters.
    pub position: [f32; 2],
    /// Optional facing yaw in radians.
    #[serde(default)]
    pub facing: Option<f32>,
}

impl From<PathPoint> for SavedPathPoint {
    fn from(point: PathPoint) -> Self {
        Self {
            time: point.time,
            position: [point.position.x, point.position.y],
            facing: point.facing,
        }
    }
}

impl From<SavedPathPoint> for PathPoint {
    fn from(point: SavedPathPoint) -> Self {
        Self {
            time: point.time,
            position: Vec2::new(point.position[0], point.position[1]),
            facing: point.facing,
        }
    }
}

/// Serializable representation of [`KeyPoseTarget`] for `.synth.ron` constraint assets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SavedKeyPoseTarget {
    /// Specific clip frame target.
    Frame {
        /// Database clip name.
        clip: String,
        /// Zero-based frame index inside the clip.
        frame: usize,
    },
    /// Database tag target.
    Tag(String),
}

impl From<KeyPoseTarget> for SavedKeyPoseTarget {
    fn from(target: KeyPoseTarget) -> Self {
        match target {
            KeyPoseTarget::Frame { clip, frame } => Self::Frame { clip, frame },
            KeyPoseTarget::Tag(tag) => Self::Tag(tag),
        }
    }
}

impl From<SavedKeyPoseTarget> for KeyPoseTarget {
    fn from(target: SavedKeyPoseTarget) -> Self {
        match target {
            SavedKeyPoseTarget::Frame { clip, frame } => Self::Frame { clip, frame },
            SavedKeyPoseTarget::Tag(tag) => Self::Tag(tag),
        }
    }
}

/// Serializable representation of [`KeyPose`] for `.synth.ron` constraint assets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedKeyPose {
    /// Seconds from clip start.
    pub time: f32,
    /// Pose target.
    pub target: SavedKeyPoseTarget,
}

impl From<KeyPose> for SavedKeyPose {
    fn from(pose: KeyPose) -> Self {
        Self {
            time: pose.time,
            target: pose.target.into(),
        }
    }
}

impl From<SavedKeyPose> for KeyPose {
    fn from(pose: SavedKeyPose) -> Self {
        Self {
            time: pose.time,
            target: pose.target.into(),
        }
    }
}

/// Serializable representation of [`SynthSettings`] with defaults for omitted RON fields.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SavedSynthSettings {
    /// Beam states kept per decision point.
    pub beam_width: usize,
    /// Jump candidates searched per state and decision.
    pub candidates: usize,
    /// Seconds between decision points.
    pub decision_interval: f32,
    /// Fixed jump cost.
    pub transition_cost: f32,
    /// Jump pose-cost weight.
    pub transition_pose_weight: f32,
    /// Maximum jump pose cost in median pose units.
    pub pose_threshold: f32,
    /// Ground position error weight.
    pub position_weight: f32,
    /// Facing error weight.
    pub facing_weight: f32,
    /// Key pose error weight.
    pub key_pose_weight: f32,
    /// Lookahead window for key pose arrival candidates, seconds.
    pub key_pose_lookahead: f32,
    /// Trajectory lookahead weight.
    pub lookahead_weight: f32,
    /// Inertialized jump blend time, seconds.
    pub blend_time: f32,
    /// Pin planted feet.
    pub foot_lock: bool,
    /// Foot-lock release time, seconds.
    pub foot_release: f32,
    /// Allowed speed margin above the database top clip speed.
    pub speed_margin: f32,
}

impl Default for SavedSynthSettings {
    fn default() -> Self {
        SynthSettings::default().into()
    }
}

impl From<SynthSettings> for SavedSynthSettings {
    fn from(s: SynthSettings) -> Self {
        Self {
            beam_width: s.beam_width,
            candidates: s.candidates,
            decision_interval: s.decision_interval,
            transition_cost: s.transition_cost,
            transition_pose_weight: s.transition_pose_weight,
            pose_threshold: s.pose_threshold,
            position_weight: s.position_weight,
            facing_weight: s.facing_weight,
            key_pose_weight: s.key_pose_weight,
            key_pose_lookahead: s.key_pose_lookahead,
            lookahead_weight: s.lookahead_weight,
            blend_time: s.blend_time,
            foot_lock: s.foot_lock,
            foot_release: s.foot_release,
            speed_margin: s.speed_margin,
        }
    }
}

impl From<SavedSynthSettings> for SynthSettings {
    fn from(s: SavedSynthSettings) -> Self {
        Self {
            beam_width: s.beam_width,
            candidates: s.candidates,
            decision_interval: s.decision_interval,
            transition_cost: s.transition_cost,
            transition_pose_weight: s.transition_pose_weight,
            pose_threshold: s.pose_threshold,
            position_weight: s.position_weight,
            facing_weight: s.facing_weight,
            key_pose_weight: s.key_pose_weight,
            key_pose_lookahead: s.key_pose_lookahead,
            lookahead_weight: s.lookahead_weight,
            blend_time: s.blend_time,
            foot_lock: s.foot_lock,
            foot_release: s.foot_release,
            speed_margin: s.speed_margin,
        }
    }
}

#[derive(Deserialize)]
struct VersionHeader {
    version: u32,
}

/// Saved motion-synthesis constraint asset (`.synth.ron`, ADR-15747).
///
/// Captures the authored path points (or source sequence/track reference), [`SpeedProfile`],
/// project [`VerbTable`], timed [`VerbCue`]s, explicit [`SavedKeyPose`]s, seed, and
/// [`SavedSynthSettings`]. Compiles deterministically into a [`SynthRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SynthConstraintAsset {
    /// Format version (`SYNTH_CONSTRAINT_FORMAT_VERSION`).
    #[serde(default = "default_constraint_version")]
    pub version: u32,
    /// Synthesized clip name (1..=128 ASCII letters, digits, `_`, `-`, `.`).
    pub name: String,
    /// Project-relative motion database asset path (e.g. `"anim/hero.motiondb.ron"`).
    pub database: String,
    /// Optional source sequence asset path (`.seq.ron`).
    #[serde(default)]
    pub sequence: Option<String>,
    /// Optional source track name inside `sequence`.
    #[serde(default)]
    pub track: Option<String>,
    /// Authored ground path waypoints (optional when compiled with a live override path).
    #[serde(default)]
    pub path: Vec<SavedPathPoint>,
    /// Optional piecewise-linear speed profile over normalized path distance.
    #[serde(default)]
    pub speed_profile: SpeedProfile,
    /// Typed verb table mapping authoring verbs to motion-database tags.
    #[serde(default)]
    pub verb_table: VerbTable,
    /// Timed verb cues resolved through `verb_table`.
    #[serde(default)]
    pub verbs: Vec<VerbCue>,
    /// Explicit key poses (frame or tag).
    #[serde(default)]
    pub poses: Vec<SavedKeyPose>,
    /// Deterministic tie-break seed.
    #[serde(default)]
    pub seed: u64,
    /// Synthesis search and post-processing settings.
    #[serde(default)]
    pub settings: SavedSynthSettings,
}

impl Default for SynthConstraintAsset {
    fn default() -> Self {
        Self {
            version: SYNTH_CONSTRAINT_FORMAT_VERSION,
            name: "synth".into(),
            database: String::new(),
            sequence: None,
            track: None,
            path: Vec::new(),
            speed_profile: SpeedProfile::default(),
            verb_table: VerbTable::default(),
            verbs: Vec::new(),
            poses: Vec::new(),
            seed: 0,
            settings: SavedSynthSettings::default(),
        }
    }
}

fn valid_synth_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= SYNTH_MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

impl SynthConstraintAsset {
    /// Validates version, name, speed profile, verb table, verb cues, poses, settings, and any
    /// embedded path points.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError`] describing the first violation.
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.version != SYNTH_CONSTRAINT_FORMAT_VERSION {
            return Err(ConstraintError::UnsupportedVersion {
                found: self.version,
                supported: SYNTH_CONSTRAINT_FORMAT_VERSION,
            });
        }
        if !valid_synth_name(&self.name) {
            return Err(ConstraintError::Invalid(format!(
                "clip name {:?} must be 1..={SYNTH_MAX_NAME} ASCII letters, digits, '_', '-' or '.'",
                self.name
            )));
        }
        let settings: SynthSettings = self.settings.into();
        check_settings(&settings)?;
        self.speed_profile.validate()?;
        self.verb_table.validate()?;
        if self.verbs.len() + self.poses.len() > SYNTH_MAX_KEY_POSES {
            return Err(ConstraintError::Invalid(format!(
                "{} combined verb cues and key poses; at most {SYNTH_MAX_KEY_POSES}",
                self.verbs.len() + self.poses.len()
            )));
        }
        for (index, cue) in self.verbs.iter().enumerate() {
            if !cue.time.is_finite() || cue.time < 0.0 || cue.time > SYNTH_MAX_DURATION {
                return Err(ConstraintError::Invalid(format!(
                    "verb cue {index}: time {} must be finite in 0..={SYNTH_MAX_DURATION}",
                    cue.time
                )));
            }
            if self.verb_table.resolve(&cue.verb).is_none() {
                return Err(ConstraintError::UnknownVerb {
                    index,
                    verb: cue.verb.clone(),
                });
            }
        }
        for (index, pose) in self.poses.iter().enumerate() {
            if !pose.time.is_finite() || pose.time < 0.0 || pose.time > SYNTH_MAX_DURATION {
                return Err(ConstraintError::Invalid(format!(
                    "key pose {index}: time {} must be finite in 0..={SYNTH_MAX_DURATION}",
                    pose.time
                )));
            }
        }
        if !self.path.is_empty() {
            let raw: Vec<PathPoint> = self.path.iter().copied().map(PathPoint::from).collect();
            check_path(&raw)?;
        }
        Ok(())
    }

    /// Serializes this validated constraint asset as deterministic pretty RON.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError`] on validation or serialization failure.
    pub fn to_ron(&self) -> Result<String, ConstraintError> {
        self.validate()?;
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| ConstraintError::Parse(e.to_string()))
    }

    /// Parses and validates a `.synth.ron` constraint asset document.
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError::UnsupportedVersion`], [`ConstraintError::Parse`], or validation
    /// errors.
    pub fn from_ron(text: &str) -> Result<Self, ConstraintError> {
        if let Ok(header) = ron::from_str::<VersionHeader>(text)
            && header.version != SYNTH_CONSTRAINT_FORMAT_VERSION
        {
            return Err(ConstraintError::UnsupportedVersion {
                found: header.version,
                supported: SYNTH_CONSTRAINT_FORMAT_VERSION,
            });
        }
        let asset: Self = ron::from_str(text).map_err(|e| ConstraintError::Parse(e.to_string()))?;
        asset.validate()?;
        Ok(asset)
    }

    /// Compiles this constraint asset into a [`SynthRequest`], applying [`Self::speed_profile`]
    /// and resolving every [`VerbCue`] through [`Self::verb_table`] into a tag [`KeyPose`].
    ///
    /// Pass `override_path = Some(live_points)` when synthesizing from a live sequencer track so
    /// the live track's waypoints replace the embedded [`Self::path`].
    ///
    /// # Errors
    ///
    /// Returns [`ConstraintError`] when validation fails, the path is missing/invalid, a verb is
    /// unknown, or any cue/pose time falls past the retimed path duration.
    pub fn compile_request(
        &self,
        override_path: Option<&[PathPoint]>,
    ) -> Result<SynthRequest, ConstraintError> {
        self.validate()?;
        let raw_owned: Vec<PathPoint>;
        let raw: &[PathPoint] = match override_path {
            Some(points) => points,
            None => {
                raw_owned = self.path.iter().copied().map(PathPoint::from).collect();
                &raw_owned
            }
        };
        let path = self.speed_profile.retime_path(raw)?;
        let duration = path.last().map_or(0.0, |p| p.time);

        let mut poses = Vec::with_capacity(self.verbs.len() + self.poses.len());
        for (index, cue) in self.verbs.iter().enumerate() {
            if cue.time > duration + 1e-4 {
                return Err(ConstraintError::Invalid(format!(
                    "verb cue {index} at {} s is outside the retimed path (0 to {duration} s)",
                    cue.time
                )));
            }
            let entry = self
                .verb_table
                .resolve(&cue.verb)
                .ok_or_else(|| ConstraintError::UnknownVerb {
                    index,
                    verb: cue.verb.clone(),
                })?;
            poses.push(KeyPose {
                time: cue.time,
                target: KeyPoseTarget::Tag(entry.tag.clone()),
            });
        }
        for (index, pose) in self.poses.iter().enumerate() {
            if pose.time > duration + 1e-4 {
                return Err(ConstraintError::Invalid(format!(
                    "key pose {index} at {} s is outside the retimed path (0 to {duration} s)",
                    pose.time
                )));
            }
            poses.push(KeyPose::from(pose.clone()));
        }
        Ok(SynthRequest {
            name: self.name.clone(),
            path,
            poses,
            seed: self.seed,
            settings: self.settings.into(),
        })
    }
}

/// Compiles `asset` (optionally using `override_path` from a live sequencer track) and runs
/// [`synthesize`] over `source`, returning both the compiled [`SynthRequest`] and [`SynthResult`].
///
/// # Errors
///
/// Returns [`ConstraintError`] on asset validation, verb lookup, speed-profile retiming, or
/// underlying [`SynthError`] failure.
pub fn synthesize_with_constraints(
    source: &SynthSource<'_>,
    asset: &SynthConstraintAsset,
    override_path: Option<&[PathPoint]>,
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<(SynthRequest, SynthResult), ConstraintError> {
    asset.validate()?;
    let raw_owned: Vec<PathPoint>;
    let raw: &[PathPoint] = match override_path {
        Some(points) => points,
        None => {
            raw_owned = asset.path.iter().copied().map(PathPoint::from).collect();
            &raw_owned
        }
    };
    let retimed = asset.speed_profile.retime_path(raw)?;
    let top_speed = source
        .database
        .clip_speeds()
        .iter()
        .copied()
        .filter(|s| s.is_finite())
        .fold(0.0f32, f32::max);
    for (segment, pair) in retimed.windows(2).enumerate() {
        let speed = pair[0].position.distance(pair[1].position) / (pair[1].time - pair[0].time);
        if speed > top_speed * (1.0 + asset.settings.speed_margin) + 1e-4 {
            return Err(ConstraintError::Synth(SynthError::Infeasible {
                segment,
                speed,
                top_speed,
            }));
        }
    }
    let request = asset.compile_request(override_path)?;
    let result = synthesize(source, &request, progress)?;
    Ok((request, result))
}
