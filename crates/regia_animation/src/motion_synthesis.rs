// SPDX-License-Identifier: MPL-2.0
//! Constraint-driven motion synthesis from a motion database (gap C59-ML1, ADR-10991).
//!
//! [`synthesize`] composes a new [`AnimationClip`] from the clips of a [`MotionDatabase`] so the
//! character follows a timed root path (`{ time, position, facing? }` points on the ground) and
//! reaches timed key poses (a given database frame, or any frame with a tag). No model, no
//! network, no randomness: the same database, clips and request always give the same clip, bit
//! for bit.
//!
//! The pipeline:
//!
//! 1. **Check.** The path needs at least two points, the first at time 0, strictly increasing
//!    times and finite values, and the output frame count (`duration * sample_rate`) and
//!    trajectory horizon may not exceed [`SYNTH_MAX_FRAMES`] (refused up front with
//!    [`SynthError::BadRequest`]). A path segment faster than the database's top clip speed (plus
//!    [`SynthSettings::speed_margin`]) is refused with [`SynthError::Infeasible`] naming the
//!    segment, instead of a clip that cannot keep up.
//! 2. **Search.** An offline motion-matching run on a timeline at the database's sample rate. At
//!    every decision point ([`SynthSettings::decision_interval`]) each state of a bounded beam
//!    ([`SynthSettings::beam_width`]) may keep playing or jump to one of the database's cheapest
//!    frames for a query built from the playing pose and the path ahead (the trajectory groups),
//!    plus, inside [`SynthSettings::key_pose_lookahead`] of a key pose, frames that arrive at the
//!    key pose exactly on time. A jump is allowed only where the pose part of its cost is under a
//!    threshold (key-pose arrivals pay their pose cost instead). Each child plays forward to the
//!    next decision point, accumulating the squared ground and facing error against the path, the
//!    jump costs and the key-pose distance. The beam keeps the cheapest children, at most one per
//!    database frame; the cheapest final state wins.
//! 3. **Post.** The chosen frames are sampled into poses (root relative to its own ground point),
//!    every jump is inertialized ([`crate::inertialize`]), the root's ground motion is integrated
//!    from the clips' root motion, then warped on a timeline that includes every database sample
//!    time and every path point time: a piecewise-linear yaw correction (zero at the points
//!    without a facing) makes the facing exact at points that give one, and a piecewise-linear
//!    translation correction (the residual at each path point spread over the neighboring
//!    segments) puts the root exactly on every path point at its time. Finally each foot is
//!    pinned where it touched down for every planted key (the database's contact labels,
//!    including interior path times inside a planted span) and released over
//!    [`SynthSettings::foot_release`], with two-bone IK for a leg chain or a direct foot offset
//!    for a foot parented to the root.
//! 4. **Measure.** [`SynthReport`]: the path error before and after the warp, the facing error,
//!    the mean and largest foot slide per contact ([`foot_skate`]), the transitions, the total
//!    cost and, per key pose, the pose distance at its time ([`clip_pose_distance`]) against the
//!    database's median nearest-neighbor pose distance ([`median_pose_nn`]).
//!
//! The output clip keys every joint at every frame (translation and rotation; scale only when it
//! changes) and plays in object space like the database clips (root motion in the root joint's
//! tracks). [`encode_clip_file`] writes it as an ordinary lossless cooked clip.

// Sources (read as public papers and talks; nothing ported, the code is original): motion graphs
// and graph search over transition points (L. Kovar, M. Gleicher and F. Pighin, "Motion Graphs",
// SIGGRAPH 2002; O. Arikan and D. A. Forsyth, "Interactive Motion Generation from Examples",
// SIGGRAPH 2002; A. Safonova and J. K. Hodgins, "Construction and Optimal Search of Interpolated
// Motion Graphs", SIGGRAPH 2007), the feature query that drives the candidate search (S. Clavet,
// "Motion Matching and the Road to Next-Gen Animation", GDC 2016) and the transition blend
// (D. Bollo, "Inertialization: High-Performance Animation Transitions", GDC 2018, through the
// crate's existing inertializer). The bounded beam with one state per database frame, the
// key-pose arrival candidates, the piecewise-linear root and yaw warp with exact keys at the path
// times and the touchdown pin with a timed release are this module's own design.

use regia_core::math::{Mat4, Quat, Vec2, Vec3, det_atan2, det_cos, det_sin};

use crate::clip::{AnimationClip, JointTrack, TrackCurve};
use crate::ik::{IkChain, solve_two_bone_into};
use crate::inertialize::{DecayMethod, Inertializer, Switch};
use crate::motion_matching::contacts::label_contacts;
use crate::motion_matching::{
    ContactSettings, Exclusion, FeatureGroup, MotionDatabase, SearchFilter, TrajectoryPoint, mirror_pose,
};
use crate::pose::Pose;
use crate::skeleton::Skeleton;

mod authoring;
pub use authoring::{
    ConstraintError, SYNTH_CONSTRAINT_FORMAT_VERSION, SYNTH_MAX_NAME, SYNTH_MAX_SPEED,
    SYNTH_MAX_SPEED_POINTS, SYNTH_MAX_VERBS, SYNTH_MIN_SPEED, SavedKeyPose, SavedKeyPoseTarget,
    SavedPathPoint, SavedSynthSettings, SpeedPoint, SpeedProfile, SynthConstraintAsset,
    VERB_TABLE_FORMAT_VERSION, VerbCue, VerbEntry, VerbTable, segment_speeds, synthesize_with_constraints,
};

/// The longest path [`synthesize`] accepts, seconds.
pub const SYNTH_MAX_DURATION: f32 = 600.0;
/// The most path points a request may give.
pub const SYNTH_MAX_PATH_POINTS: usize = 4096;
/// The most key poses a request may give.
pub const SYNTH_MAX_KEY_POSES: usize = 256;
/// The widest beam (and the most candidates per state).
pub const SYNTH_MAX_BEAM: usize = 32;
/// The most output frames [`synthesize`] will produce (600 s at 120 Hz, plus the end key).
pub const SYNTH_MAX_FRAMES: usize = 72_001;

/// The feature groups that describe the pose (not the path): what a key-pose distance and a
/// jump's pose cost compare.
const POSE_GROUPS: [FeatureGroup; 5] = [
    FeatureGroup::RootVelocity,
    FeatureGroup::FootPosition,
    FeatureGroup::FootVelocity,
    FeatureGroup::PosePosition,
    FeatureGroup::PoseVelocity,
];

/// The trajectory groups the lookahead term compares.
const PATH_GROUPS: [FeatureGroup; 2] = [
    FeatureGroup::TrajectoryPosition,
    FeatureGroup::TrajectoryDirection,
];

/// One point of the root path, on the ground (world `x`, `z`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathPoint {
    /// Seconds from the clip start. The first point is at 0; times strictly increase.
    pub time: f32,
    /// Where the root stands at `time`, meters (world `x`, `z`).
    pub position: Vec2,
    /// The yaw the character faces at `time`, radians (0 faces `+Z`, positive turns toward `+X`).
    /// `None` = no facing constraint (the search faces along the path).
    pub facing: Option<f32>,
}

/// What a key pose asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum KeyPoseTarget {
    /// The pose of frame `frame` (counted from the clip's first database frame) of the database
    /// clip named `clip`.
    Frame {
        /// Database clip name ([`crate::motion_matching::ClipRange::name`]).
        clip: String,
        /// Frame inside the clip, from 0.
        frame: usize,
    },
    /// Any frame that carries this database tag.
    Tag(String),
}

/// A pose the clip must show at a time.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyPose {
    /// Seconds from the clip start, within the path's duration.
    pub time: f32,
    /// The pose.
    pub target: KeyPoseTarget,
}

/// Search and post-processing settings. The defaults suit a locomotion database at 30 Hz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SynthSettings {
    /// States kept at every decision point (1 to [`SYNTH_MAX_BEAM`]; default 8).
    pub beam_width: usize,
    /// Jump candidates searched per state and decision (1 to [`SYNTH_MAX_BEAM`]; default 6).
    pub candidates: usize,
    /// Seconds between decision points (default 0.2; at least one database frame).
    pub decision_interval: f32,
    /// Fixed cost of every jump (default 0.05).
    pub transition_cost: f32,
    /// Cost per unit of the jump's pose cost relative to the median nearest-neighbor pose
    /// distance (default 0.05).
    pub transition_pose_weight: f32,
    /// A jump is allowed only where its pose cost is at most this many median nearest-neighbor
    /// pose distances (default 6). Key-pose arrivals are exempt and pay their pose cost.
    pub pose_threshold: f32,
    /// Cost per square meter of ground error per second (default 4).
    pub position_weight: f32,
    /// Cost per square radian of facing error per second (default 1).
    pub facing_weight: f32,
    /// Cost of a key pose's distance relative to the median nearest-neighbor pose distance
    /// (default 10); a tag key pose that is missed costs 4 of these.
    pub key_pose_weight: f32,
    /// Seconds before a key pose during which arrival candidates are offered (default 1.5).
    pub key_pose_lookahead: f32,
    /// Weight of the path-ahead term (the trajectory groups of the query at each decision,
    /// relative to the database's median jump cost; default 0.25).
    pub lookahead_weight: f32,
    /// Seconds an inertialized jump blends over (default 0.25).
    pub blend_time: f32,
    /// Pin planted feet (default true).
    pub foot_lock: bool,
    /// Seconds a released foot takes to return to the animated pose (default 0.1).
    pub foot_release: f32,
    /// Fraction above the database's top clip speed a path segment may ask for before it is
    /// infeasible (default 0.1: the root warp absorbs that much).
    pub speed_margin: f32,
}

impl Default for SynthSettings {
    fn default() -> Self {
        Self {
            beam_width: 8,
            candidates: 6,
            decision_interval: 0.2,
            transition_cost: 0.05,
            transition_pose_weight: 0.05,
            pose_threshold: 6.0,
            position_weight: 4.0,
            facing_weight: 1.0,
            key_pose_weight: 10.0,
            key_pose_lookahead: 1.5,
            lookahead_weight: 0.25,
            blend_time: 0.25,
            foot_lock: true,
            foot_release: 0.1,
            speed_margin: 0.1,
        }
    }
}

/// A synthesis request.
#[derive(Clone, Debug, PartialEq)]
pub struct SynthRequest {
    /// The output clip's name.
    pub name: String,
    /// The root path.
    pub path: Vec<PathPoint>,
    /// Key poses, any order.
    pub poses: Vec<KeyPose>,
    /// Breaks exact cost ties between candidates (a different seed may pick a different but
    /// equally cheap clip; the same seed always picks the same one).
    pub seed: u64,
    /// Settings.
    pub settings: SynthSettings,
}

/// The data a synthesis reads: a database and the clips and skeleton it was built from (clip
/// `i` is the entry [`crate::motion_matching::ClipRange::source`] `i`).
#[derive(Clone, Copy, Debug)]
pub struct SynthSource<'a> {
    /// The database.
    pub database: &'a MotionDatabase,
    /// Its skeleton.
    pub skeleton: &'a Skeleton,
    /// Its clips, by entry.
    pub clips: &'a [AnimationClip],
}

/// Why a synthesis failed. [`SynthError::code`] is the agent protocol's reason code.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum SynthError {
    /// The request or its settings are malformed.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// A path point is malformed.
    #[error("bad path point {index}: {reason}")]
    BadPath {
        /// Index of the point.
        index: usize,
        /// What is wrong.
        reason: String,
    },
    /// A key pose names a clip the database lacks.
    #[error("key pose {index}: the database has no clip named {clip:?}")]
    UnknownClip {
        /// Index of the key pose.
        index: usize,
        /// The name.
        clip: String,
    },
    /// A key pose's frame is past its clip.
    #[error("key pose {index}: frame {frame} is past the clip's {frames} frames")]
    BadFrame {
        /// Index of the key pose.
        index: usize,
        /// The frame asked for.
        frame: usize,
        /// Frames in the clip.
        frames: usize,
    },
    /// A key pose names a tag the database lacks (or no frame may land on it).
    #[error("key pose {index}: no target frame carries the tag {tag:?}")]
    UnknownTag {
        /// Index of the key pose.
        index: usize,
        /// The tag.
        tag: String,
    },
    /// A path segment is faster than the database can move.
    #[error("path segment {segment} asks for {speed} m/s; the database's top speed is {top_speed} m/s")]
    Infeasible {
        /// The segment (from point `segment` to point `segment + 1`).
        segment: usize,
        /// The segment's speed, m/s.
        speed: f32,
        /// The database's top clip speed, m/s.
        top_speed: f32,
    },
    /// The clips or the skeleton do not match the database.
    #[error("the source does not match the database: {0}")]
    SourceMismatch(String),
    /// The progress callback asked to stop.
    #[error("cancelled")]
    Cancelled,
    /// A measurement could not be made (the output clip did not rebuild into features).
    #[error("measurement failed: {0}")]
    Measure(String),
}

impl SynthError {
    /// The reason code: `synth_bad_request`, `synth_bad_path`, `synth_unknown_clip`,
    /// `synth_bad_frame`, `synth_unknown_tag`, `synth_infeasible`, `synth_source_mismatch`,
    /// `synth_cancelled` or `synth_measure_failed`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            SynthError::BadRequest(_) => "synth_bad_request",
            SynthError::BadPath { .. } => "synth_bad_path",
            SynthError::UnknownClip { .. } => "synth_unknown_clip",
            SynthError::BadFrame { .. } => "synth_bad_frame",
            SynthError::UnknownTag { .. } => "synth_unknown_tag",
            SynthError::Infeasible { .. } => "synth_infeasible",
            SynthError::SourceMismatch(_) => "synth_source_mismatch",
            SynthError::Cancelled => "synth_cancelled",
            SynthError::Measure(_) => "synth_measure_failed",
        }
    }
}

/// One jump of the result.
#[derive(Clone, Debug, PartialEq)]
pub struct SynthTransition {
    /// Clip time of the jump, seconds.
    pub time: f32,
    /// The database clip playing before it (`None` for the first pick).
    pub from_clip: Option<String>,
    /// The database clip after it.
    pub to_clip: String,
    /// The clip time it lands on, seconds.
    pub to_time: f32,
    /// The pose part of the jump's cost (normalized squared distance).
    pub pose_cost: f32,
}

/// How one key pose came out.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyPoseResult {
    /// Its time, seconds.
    pub time: f32,
    /// `clip#frame` or `tag:<name>`.
    pub target: String,
    /// The pose distance at `time` to the target frame (for a tag: to the nearest tagged frame).
    pub pose_distance: f32,
    /// For a tag: whether the database frame playing at `time` carries it.
    pub tag_present: Option<bool>,
    /// The constraint holds: a frame target's distance is zero or below the pose scale (the
    /// median nearest-neighbor pose distance, or the database's median jump cost when that
    /// median is zero), or a tag is present.
    pub reached: bool,
}

/// What a synthesis measured.
#[derive(Clone, Debug, PartialEq)]
pub struct SynthReport {
    /// Clip duration, seconds.
    pub duration: f32,
    /// Keyed frames.
    pub frames: usize,
    /// Frames per second.
    pub sample_rate: f32,
    /// Largest distance between the root and a path point at its time, after the warp, meters.
    pub max_path_error: f32,
    /// The same before the warp (how well the search alone followed the path), meters.
    pub max_search_path_error: f32,
    /// Mean of the pre-warp error over the path points, meters.
    pub mean_search_path_error: f32,
    /// Largest facing error at a point that gives a facing, radians (0 when none does).
    pub max_facing_error: f32,
    /// Planted spans of at least two frames, over every foot.
    pub contacts: usize,
    /// Mean foot slide per contact, centimeters ([`foot_skate`]).
    pub foot_skate_mean_cm: f32,
    /// Largest foot slide of one contact, centimeters.
    pub foot_skate_max_cm: f32,
    /// Jumps after the first pick.
    pub transitions: usize,
    /// Every pick, the first included.
    pub transition_list: Vec<SynthTransition>,
    /// The winning state's accumulated cost.
    pub cost: f32,
    /// The database's median nearest-neighbor pose distance ([`median_pose_nn`]).
    pub median_pose_nn: f32,
    /// The pose cost a jump may not exceed (settings threshold times the median).
    pub pose_threshold: f32,
    /// The database's top clip speed, m/s.
    pub top_speed: f32,
    /// Per key pose, in request order.
    pub key_poses: Vec<KeyPoseResult>,
    /// Beam children evaluated (a work counter).
    pub states_expanded: u64,
}

/// A synthesized clip and its report.
#[derive(Clone, Debug)]
pub struct SynthResult {
    /// The clip.
    pub clip: AnimationClip,
    /// The measurements.
    pub report: SynthReport,
    /// The database frame shown at each keyed frame.
    pub source_frames: Vec<usize>,
    /// Per keyed frame, per schema foot: planted (the database's contact labels).
    pub planted: Vec<Vec<bool>>,
}

/// Foot-slide statistics ([`foot_skate`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkateStats {
    /// Planted spans of at least two frames, over every foot.
    pub contacts: usize,
    /// Mean slide per contact, centimeters.
    pub mean_cm: f32,
    /// Largest slide of one contact, centimeters.
    pub max_cm: f32,
}

// ---- Small math --------------------------------------------------------------------------------

fn wrap_angle(angle: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let wrapped = (angle + PI).rem_euclid(TAU) - PI;
    if wrapped <= -PI { wrapped + TAU } else { wrapped }
}

/// Rotate a ground vector (`x`, `z`) by `yaw` about `+Y`.
fn rot2(yaw: f32, v: Vec2) -> Vec2 {
    let (s, c) = (det_sin(yaw), det_cos(yaw));
    Vec2::new(c * v.x + s * v.y, -s * v.x + c * v.y)
}

fn yaw_quat(yaw: f32) -> Quat {
    let half = 0.5 * yaw;
    Quat::from_xyzw(0.0, det_sin(half), 0.0, det_cos(half))
}

fn ground_matrix(position: Vec2, yaw: f32) -> Mat4 {
    Mat4::from_rotation_translation(yaw_quat(yaw), Vec3::new(position.x, 0.0, position.y))
}

/// Ground position and yaw of an object-space matrix (`forward` is the schema's forward axis).
fn ground_of(matrix: &Mat4, forward: Vec3) -> (Vec2, f32) {
    let facing = matrix.transform_vector3(forward);
    let yaw = if facing.x * facing.x + facing.z * facing.z > 1e-12 {
        det_atan2(facing.x, facing.z)
    } else {
        0.0
    };
    (Vec2::new(matrix.w_axis.x, matrix.w_axis.z), yaw)
}

/// SplitMix64 of `seed` and two values: the deterministic tie break.
fn tie_break(seed: u64, a: u64, b: u64) -> u64 {
    let mut z = seed ^ a.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ b.wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Linear interpolation of `(time, value)` knots, constant outside.
fn knots_at<T: Copy + std::ops::Add<Output = T> + std::ops::Mul<f32, Output = T>>(
    knots: &[(f32, T)],
    time: f32,
    zero: T,
) -> T {
    match knots {
        [] => zero,
        [(_, v)] => *v,
        _ => {
            let (first, last) = (knots[0], knots[knots.len() - 1]);
            if time <= first.0 {
                return first.1;
            }
            if time >= last.0 {
                return last.1;
            }
            let i = knots.partition_point(|k| k.0 <= time).max(1) - 1;
            let (a, b) = (knots[i], knots[(i + 1).min(knots.len() - 1)]);
            let span = b.0 - a.0;
            let u = if span > 0.0 { (time - a.0) / span } else { 0.0 };
            a.1 * (1.0 - u) + b.1 * u
        }
    }
}

// ---- Distances ---------------------------------------------------------------------------------

/// The pose part of the squared distance between a normalized vector and frame `frame`.
fn pose_part(database: &MotionDatabase, normalized: &[f32], frame: usize) -> Option<f32> {
    let parts = database.cost_parts(normalized, frame)?;
    Some(POSE_GROUPS.iter().map(|g| parts.groups[g.index()]).sum())
}

fn path_part(database: &MotionDatabase, normalized: &[f32], frame: usize) -> Option<f32> {
    let parts = database.cost_parts(normalized, frame)?;
    Some(PATH_GROUPS.iter().map(|g| parts.groups[g.index()]).sum())
}

/// The median nearest-neighbor pose distance of a database: over every frame (or 256 evenly
/// spaced frames of a larger database), the pose part of the normalized squared distance
/// (root velocity, feet, pose joints) to the nearest frame outside a quarter second of it in the
/// same clip; the median of those. The yardstick for key poses and the jump threshold.
#[must_use]
pub fn median_pose_nn(database: &MotionDatabase) -> f32 {
    let frames = database.len();
    let step = (frames / 256).max(1);
    let radius = (0.25 * database.schema().sample_rate).round() as usize;
    let mut costs: Vec<f32> = (0..frames)
        .step_by(step)
        .filter_map(|frame| {
            let exclude = database.exclusion_around(frame, radius);
            let query = database.features(frame)?.to_vec();
            (0..frames)
                .filter(|&other| !exclude.contains(other))
                .filter_map(|other| pose_part(database, &query, other))
                .min_by(f32::total_cmp)
        })
        .collect();
    costs.sort_by(f32::total_cmp);
    costs.get(costs.len() / 2).copied().unwrap_or(0.0)
}

/// The pose distance between `clip` at `time` and database frame `target`: the clip is rebuilt
/// into features with the database's schema (as a clip that does not loop), the frame nearest to
/// `time` is normalized with the database's statistics, and the pose part of the squared
/// distance (root velocity, feet, pose joints) is returned.
///
/// # Errors
///
/// [`SynthError::Measure`] when the clip does not build into features or `target` is past the
/// database.
pub fn clip_pose_distance(
    source: &SynthSource<'_>,
    clip: &AnimationClip,
    time: f32,
    target: usize,
) -> Result<f32, SynthError> {
    let normalized = clip_features_at(source, clip, &[time])?;
    let row = normalized
        .first()
        .ok_or_else(|| SynthError::Measure("no frame".into()))?;
    pose_part(source.database, row, target)
        .ok_or_else(|| SynthError::Measure(format!("frame {target} is past the database")))
}

/// The normalized feature vectors of `clip` at `times`, in the database's space.
fn clip_features_at(
    source: &SynthSource<'_>,
    clip: &AnimationClip,
    times: &[f32],
) -> Result<Vec<Vec<f32>>, SynthError> {
    let db = source.database;
    let built = MotionDatabase::build(
        source.skeleton,
        &[crate::motion_matching::MotionClip { clip, looping: false }],
        db.schema().clone(),
    )
    .map_err(|e| SynthError::Measure(e.to_string()))?;
    times
        .iter()
        .map(|&time| {
            let frame = built
                .frame_at(0, time)
                .ok_or_else(|| SynthError::Measure(format!("no frame at {time}")))?;
            let query = built
                .frame_query(frame)
                .ok_or_else(|| SynthError::Measure(format!("no features at {time}")))?;
            db.normalize(&query)
                .map_err(|e| SynthError::Measure(e.to_string()))
        })
        .collect()
}

/// Foot slide during contact: for every foot, every run of at least two consecutive frames
/// planted in `planted` (per keyed frame `k`, at time `k / sample_rate` clamped to the clip,
/// plus any off-grid track key times in `clip` falling strictly inside the planted span, per foot
/// in `feet` order), the largest ground distance (`x`, `z`) the foot moves from where the run
/// started. Returns the count, the mean and the largest, in centimeters.
#[must_use]
pub fn foot_skate(
    skeleton: &Skeleton,
    clip: &AnimationClip,
    feet: &[u32],
    planted: &[Vec<bool>],
    sample_rate: f32,
) -> SkateStats {
    if !(sample_rate.is_finite() && sample_rate > 0.0) || feet.is_empty() || planted.is_empty() {
        return SkateStats::default();
    }
    let sample_times: Vec<f32> = (0..planted.len())
        .map(|k| (k as f32 / sample_rate).min(clip.duration))
        .collect();
    // Collect any off-grid track key times inside the clip so between-sample root or joint
    // corners during a planted contact cannot hide foot slide from the metric.
    let mut extra_times: Vec<f32> = Vec::new();
    for track in &clip.tracks {
        if let TrackCurve::Animated { times, .. } = &track.translations {
            extra_times.extend(times.iter().copied());
        }
        if let TrackCurve::Animated { times, .. } = &track.rotations {
            extra_times.extend(times.iter().copied());
        }
        if let TrackCurve::Animated { times, .. } = &track.scales {
            extra_times.extend(times.iter().copied());
        }
    }
    extra_times.retain(|t| t.is_finite() && *t >= 0.0 && *t <= clip.duration);
    extra_times.sort_by(f32::total_cmp);
    extra_times.dedup();
    extra_times.retain(|t| {
        let idx = sample_times.partition_point(|s| *s < *t);
        let near_right = sample_times.get(idx).is_some_and(|s| (*s - *t).abs() <= 1e-6);
        let near_left = idx
            .checked_sub(1)
            .and_then(|i| sample_times.get(i))
            .is_some_and(|s| (*s - *t).abs() <= 1e-6);
        !(near_right || near_left)
    });

    let mut pose = skeleton.bind_pose_pose();
    let mut globals = Vec::new();
    let mut sample_foot_positions = |times: &[f32]| -> Vec<Vec<Vec2>> {
        let mut out: Vec<Vec<Vec2>> = vec![Vec::with_capacity(times.len()); feet.len()];
        for &time in times {
            skeleton.bind_pose_into(&mut pose);
            clip.sample_pose(time, &mut pose);
            skeleton.globals_into(&pose, None, &mut globals);
            for (f, &joint) in feet.iter().enumerate() {
                let p = globals
                    .get(joint as usize)
                    .map_or(Vec3::ZERO, |m| m.w_axis.truncate());
                out[f].push(Vec2::new(p.x, p.z));
            }
        }
        out
    };
    let positions = sample_foot_positions(&sample_times);
    let extra_positions = if extra_times.is_empty() {
        Vec::new()
    } else {
        sample_foot_positions(&extra_times)
    };

    let mut slides = Vec::new();
    for (f, track) in positions.iter().enumerate() {
        let mut k = 0;
        while k < planted.len() {
            if !planted[k].get(f).copied().unwrap_or(false) {
                k += 1;
                continue;
            }
            let start = k;
            let mut slide = 0.0f32;
            while k < planted.len() && planted[k].get(f).copied().unwrap_or(false) {
                slide = slide.max(track[k].distance(track[start]));
                k += 1;
            }
            if k - start >= 2 {
                if !extra_times.is_empty() {
                    let t_start = sample_times[start];
                    let t_end = sample_times[k - 1];
                    let lo = extra_times.partition_point(|&t| t <= t_start);
                    let hi = extra_times.partition_point(|&t| t < t_end);
                    for &pos in &extra_positions[f][lo..hi] {
                        slide = slide.max(pos.distance(track[start]));
                    }
                }
                slides.push(slide * 100.0);
            }
        }
    }
    if slides.is_empty() {
        return SkateStats::default();
    }
    SkateStats {
        contacts: slides.len(),
        mean_cm: slides.iter().sum::<f32>() / slides.len() as f32,
        max_cm: slides.iter().copied().fold(0.0, f32::max),
    }
}

/// Write `clip` as a cooked clip file (the lossless payload in the cooked container, asset id
/// derived from the clip name under `motion-synthesis/`), the format `regia cook` writes for a
/// clip. The same clip always gives the same bytes.
///
/// # Errors
///
/// The encoding failed (pathological sizes only).
pub fn encode_clip_file(clip: &AnimationClip) -> Result<Vec<u8>, String> {
    use regia_asset::{
        AssetId, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file, pack_importer_version,
    };
    let payload = clip
        .to_cooked_payload()
        .map_err(|e| format!("cannot encode {:?}: {e}", clip.name))?;
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: crate::cooked::clip_type_tag(),
        asset_id: AssetId::sub_asset(AssetId::NIL, &format!("motion-synthesis/{}", clip.name)),
        importer_version: pack_importer_version(1, 0, 0),
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    encode_cooked_file(&header, &payload).map_err(|e| format!("cannot encode {:?}: {e}", clip.name))
}

// ---- Preparation -------------------------------------------------------------------------------

/// Per database frame: what follows it and how the root moves to it.
struct FrameTable {
    next: Vec<Option<usize>>,
    prev: Vec<Option<usize>>,
    /// Ground step to the next frame in the frame's own character frame, and the yaw change.
    step: Vec<(Vec2, f32)>,
}

/// Samples database frames into local poses (mirrored ranges mirrored).
struct Poser<'a> {
    source: &'a SynthSource<'a>,
    bind: Pose,
    globals: Vec<Mat4>,
}

impl<'a> Poser<'a> {
    fn new(source: &'a SynthSource<'a>) -> Self {
        Self {
            source,
            bind: source.skeleton.bind_pose_pose(),
            globals: Vec::new(),
        }
    }

    /// The local pose of database clip range `range` at clip time `time`.
    fn sample_range(&self, range: usize, time: f32, out: &mut Pose) {
        out.clone_from(&self.bind);
        let db = self.source.database;
        let Some(clip_range) = db.clips().get(range) else {
            return;
        };
        if let Some(clip) = self.source.clips.get(clip_range.source) {
            clip.sample_pose(time, out);
        }
        if clip_range.mirrored && !db.mirror_partners().is_empty() {
            mirror_pose(out, db.mirror_partners());
        }
    }

    fn sample_frame(&self, frame: usize, out: &mut Pose) {
        if let Some(at) = self.source.database.frame(frame) {
            self.sample_range(at.clip, at.time, out);
        }
    }

    /// Object-space matrix of the root joint of `pose`.
    fn root_matrix(&mut self, pose: &Pose) -> Mat4 {
        let root = self.source.database.schema().root_joint as usize;
        self.source.skeleton.globals_into(pose, None, &mut self.globals);
        self.globals.get(root).copied().unwrap_or(Mat4::IDENTITY)
    }

    /// Object-space root matrix at an unwrapped clip time of a range (laps of a looping clip
    /// compose the lap transform).
    fn root_at(&mut self, range: usize, time: f32, scratch: &mut Pose) -> Mat4 {
        let db = self.source.database;
        let Some(clip_range) = db.clips().get(range) else {
            return Mat4::IDENTITY;
        };
        let duration = clip_range.duration;
        if clip_range.looping && duration > 0.0 && time > duration {
            let laps = (time / duration).floor();
            let local = (time - laps * duration).clamp(0.0, duration);
            self.sample_range(range, duration, scratch);
            let end = self.root_matrix(scratch);
            self.sample_range(range, 0.0, scratch);
            let start = self.root_matrix(scratch);
            let lap = end * start.inverse();
            let mut power = Mat4::IDENTITY;
            for _ in 0..laps as u32 {
                power = lap * power;
            }
            self.sample_range(range, local, scratch);
            return power * self.root_matrix(scratch);
        }
        self.sample_range(range, time.clamp(0.0, duration.max(0.0)), scratch);
        self.root_matrix(scratch)
    }
}

fn frame_table(poser: &mut Poser<'_>) -> FrameTable {
    let db = poser.source.database;
    let n = db.len();
    let rate = db.schema().sample_rate;
    let forward = db.schema().forward;
    let mut next = vec![None; n];
    let mut prev = vec![None; n];
    let mut step = vec![(Vec2::ZERO, 0.0f32); n];
    let mut scratch = poser.bind.clone();
    for (index, range) in db.clips().iter().enumerate() {
        for local in 0..range.frames {
            let frame = range.start + local;
            let following = if local + 1 < range.frames {
                Some(frame + 1)
            } else if range.looping {
                Some(range.start)
            } else {
                None
            };
            next[frame] = following;
            if let Some(f) = following {
                prev[f] = Some(frame);
            }
            let Some(at) = db.frame(frame) else { continue };
            if following.is_none() {
                continue;
            }
            let now = poser.root_at(index, at.time, &mut scratch);
            let then = poser.root_at(index, at.time + 1.0 / rate, &mut scratch);
            let (p0, y0) = ground_of(&now, forward);
            let (p1, y1) = ground_of(&then, forward);
            let delta = rot2(-y0, p1 - p0);
            let turn = wrap_angle(y1 - y0);
            if delta.is_finite() && turn.is_finite() {
                step[frame] = (delta, turn);
            }
        }
    }
    FrameTable { next, prev, step }
}

/// The reference path sampled per keyed frame (extended past the end by the trajectory horizon).
struct Reference {
    position: Vec<Vec2>,
    yaw: Vec<f32>,
}

impl Reference {
    fn at(&self, index: usize) -> (Vec2, f32) {
        let i = index.min(self.position.len().saturating_sub(1));
        (
            self.position.get(i).copied().unwrap_or(Vec2::ZERO),
            self.yaw.get(i).copied().unwrap_or(0.0),
        )
    }
}

fn path_position(path: &[PathPoint], time: f32) -> Vec2 {
    let knots: Vec<(f32, Vec2)> = path.iter().map(|p| (p.time, p.position)).collect();
    knots_at(&knots, time, Vec2::ZERO)
}

fn reference(path: &[PathPoint], rate: f32, count: usize) -> Reference {
    const WINDOW: f32 = 0.2;
    const BLEND: f32 = 1.0;
    let mut position = Vec::with_capacity(count);
    let mut yaw = Vec::with_capacity(count);
    // Before anything moves: the first facing given, else the first travel direction.
    let mut last = path.iter().find_map(|p| p.facing).unwrap_or_else(|| {
        path.windows(2)
            .map(|w| w[1].position - w[0].position)
            .find(|d| d.length() > 1e-3)
            .map_or(0.0, |d| det_atan2(d.x, d.y))
    });
    for k in 0..count {
        let t = k as f32 / rate;
        position.push(path_position(path, t));
        let travel = path_position(path, t + WINDOW) - path_position(path, t - WINDOW);
        let mut desired = if travel.length() > 2.0 * WINDOW * 0.15 {
            det_atan2(travel.x, travel.y)
        } else {
            // Standing: face the next given facing, else keep the last yaw.
            path.iter()
                .filter(|p| p.time >= t)
                .find_map(|p| p.facing)
                .unwrap_or(last)
        };
        // Within a second of a point that gives a facing, turn toward it.
        if let Some(point) = path
            .iter()
            .find(|p| p.time >= t && p.time - t < BLEND && p.facing.is_some())
        {
            let facing = point.facing.unwrap_or(desired);
            let u = 1.0 - (point.time - t) / BLEND;
            desired += wrap_angle(facing - desired) * u.clamp(0.0, 1.0);
        }
        last = wrap_angle(desired);
        yaw.push(last);
    }
    Reference { position, yaw }
}

// ---- Search ------------------------------------------------------------------------------------

/// A chosen frame: the output frame where it starts and the database frame.
#[derive(Clone, Copy, Debug)]
struct Choice {
    prev: Option<u32>,
    at: u32,
    frame: u32,
    pose_cost: f32,
}

/// One beam state at a decision point (the frame it shows there and its ground state).
#[derive(Clone, Copy, Debug)]
struct State {
    frame: usize,
    position: Vec2,
    yaw: f32,
    cost: f32,
    trail: Option<u32>,
    tie: u64,
    /// The keyed frame of the state's latest jump (`None` before the first pick or after it).
    jumped_at: Option<usize>,
}

/// A key pose resolved against the database.
#[derive(Clone, Debug)]
struct ResolvedPose {
    /// The keyed frame it applies at.
    at: usize,
    /// The target frame, or the tag mask.
    target: PoseGoal,
    label: String,
}

#[derive(Clone, Copy, Debug)]
enum PoseGoal {
    Frame(usize),
    Tag(u32),
}

struct Search<'s> {
    db: &'s MotionDatabase,
    settings: SynthSettings,
    table: &'s FrameTable,
    reference: &'s Reference,
    poses: &'s [ResolvedPose],
    rate: f32,
    median_pose: f32,
    median_jump: f32,
    threshold: f32,
    seed: u64,
    expanded: u64,
}

impl Search<'_> {
    /// The query's path part for a state at keyed frame `at`.
    fn trajectory(&self, at: usize, position: Vec2, yaw: f32) -> Vec<TrajectoryPoint> {
        self.db
            .schema()
            .trajectory_times
            .iter()
            .map(|&ahead| {
                let index = at + (ahead * self.rate).round() as usize;
                let (p, y) = self.reference.at(index);
                let local = rot2(-yaw, p - position);
                let direction = rot2(-yaw, Vec2::new(det_sin(y), det_cos(y)));
                TrajectoryPoint {
                    position: local,
                    direction,
                }
            })
            .collect()
    }

    /// The key-pose cost of showing `frame` at keyed frame `at`, the latest jump at `jumped_at`.
    /// A jump less than a blend before the key pose still shows part of the pose it left, so the
    /// remaining blend costs as much as missing the pose by that fraction.
    fn key_cost(&self, at: usize, frame: usize, jumped_at: Option<usize>) -> f32 {
        let mut cost = 0.0;
        let blend_frames = self.settings.blend_time * self.rate;
        let blending = jumped_at
            .map(|j| at.saturating_sub(j) as f32)
            .filter(|&since| since < blend_frames)
            .map_or(0.0, |since| 1.0 - since / blend_frames.max(1e-6));
        for pose in self.poses.iter().filter(|p| p.at == at) {
            cost += blending * 4.0 * self.settings.key_pose_weight;
            match pose.target {
                PoseGoal::Frame(target) => {
                    let distance = self
                        .db
                        .features(frame)
                        .and_then(|row| pose_part(self.db, row, target))
                        .unwrap_or(f32::MAX / 4.0);
                    cost += self.settings.key_pose_weight * distance / self.median_pose.max(1e-6);
                }
                PoseGoal::Tag(mask) => {
                    let has = self.db.frame_meta(frame).is_some_and(|m| m.tags & mask == mask);
                    if !has {
                        cost += 4.0 * self.settings.key_pose_weight;
                    }
                }
            }
        }
        cost
    }

    /// Play `frame` forward from keyed frame `at` for `count` frames; returns the state after.
    fn rollout(&mut self, mut state: State, at: usize, count: usize) -> State {
        self.expanded += 1;
        let dt = 1.0 / self.rate;
        let s = self.settings;
        for k in 0..count {
            let index = at + k;
            let (p, y) = self.reference.at(index);
            let position_error = state.position.distance_squared(p);
            let facing_error = wrap_angle(state.yaw - y);
            state.cost +=
                dt * (s.position_weight * position_error + s.facing_weight * facing_error * facing_error);
            state.cost += self.key_cost(index, state.frame, state.jumped_at);
            match self.table.next[state.frame] {
                Some(next) => {
                    let (delta, turn) = self.table.step[state.frame];
                    state.position += rot2(state.yaw, delta);
                    state.yaw = wrap_angle(state.yaw + turn);
                    state.frame = next;
                }
                // The clip ended: hold its last frame, which no path wants.
                None => state.cost += dt * 20.0,
            }
        }
        state
    }

    /// Whether a key pose lies within the lookahead after keyed frame `at`.
    fn pending(&self, at: usize) -> bool {
        let horizon = (self.settings.key_pose_lookahead * self.rate).round() as usize;
        self.poses.iter().any(|p| p.at >= at && p.at - at <= horizon)
    }

    /// Whether `state` (showing its frame at keyed frame `at`) shows every pending key pose's
    /// target at its time by playing on, with any blend finished.
    fn on_track(&self, state: &State, at: usize) -> bool {
        let horizon = (self.settings.key_pose_lookahead * self.rate).round() as usize;
        let blend_frames = (self.settings.blend_time * self.rate).ceil() as usize;
        let mut any = false;
        for pose in self.poses.iter().filter(|p| p.at >= at && p.at - at <= horizon) {
            if state.jumped_at.is_some_and(|j| pose.at < j + blend_frames) {
                return false;
            }
            let mut frame = state.frame;
            for _ in 0..pose.at - at {
                frame = self.table.next[frame].unwrap_or(frame);
            }
            let hit = match pose.target {
                PoseGoal::Frame(target) => frame == target,
                PoseGoal::Tag(mask) => self.db.frame_meta(frame).is_some_and(|m| m.tags & mask == mask),
            };
            if !hit {
                return false;
            }
            any = true;
        }
        any
    }

    /// Candidates for a state at decision frame `at`: `(frame, pose cost, path-ahead cost)`.
    fn candidates(
        &self,
        at: usize,
        current: Option<usize>,
        position: Vec2,
        yaw: f32,
    ) -> Vec<(usize, f32, f32)> {
        let trajectory = self.trajectory(at, position, yaw);
        let query = match current {
            Some(frame) => self.db.query_from_frame(frame, &trajectory).ok(),
            None => Some(self.db.query_with_mean_pose(&trajectory)),
        };
        let Some(normalized) = query.and_then(|q| self.db.normalize(&q).ok()) else {
            return Vec::new();
        };
        let radius = (0.25 * self.rate).round() as usize;
        let exclude = current.map_or(Exclusion::NONE, |f| self.db.exclusion_around(f, radius));
        let mut out: Vec<(usize, f32, f32)> = Vec::new();
        let push = |frame: usize, forced: bool, out: &mut Vec<(usize, f32, f32)>| {
            if exclude.contains(frame) || out.iter().any(|c| c.0 == frame) {
                return;
            }
            let pose = if current.is_some() {
                pose_part(self.db, &normalized, frame).unwrap_or(f32::MAX / 4.0)
            } else {
                0.0
            };
            if !forced && pose > self.threshold {
                return;
            }
            let ahead = path_part(self.db, &normalized, frame).unwrap_or(0.0);
            out.push((frame, pose, ahead));
        };
        for hit in self
            .db
            .search_top_k(&normalized, SearchFilter::NONE, exclude, self.settings.candidates)
        {
            push(hit.frame, false, &mut out);
        }
        // Key poses ahead: frames that land on the target on time, or tagged frames.
        let horizon = (self.settings.key_pose_lookahead * self.rate).round() as usize;
        for pose in self.poses.iter().filter(|p| p.at >= at && p.at - at <= horizon) {
            let lead = pose.at - at;
            match pose.target {
                PoseGoal::Frame(target) => {
                    let mut frame = Some(target);
                    for _ in 0..lead {
                        frame = frame.and_then(|f| self.table.prev[f]);
                    }
                    if let Some(f) = frame {
                        push(f, true, &mut out);
                    }
                    push(target, true, &mut out);
                }
                PoseGoal::Tag(mask) => {
                    let filter = SearchFilter {
                        require: mask,
                        forbid: 0,
                    };
                    for hit in
                        self.db
                            .search_top_k(&normalized, filter, exclude, self.settings.candidates.min(4))
                    {
                        push(hit.frame, true, &mut out);
                    }
                }
            }
        }
        out
    }
}

/// Compose a clip that follows `request` from `source` (module docs). `progress` is called with
/// the search's fraction done (0 to 1) after each decision point and then once per post stage;
/// returning `false` cancels.
///
/// # Errors
///
/// [`SynthError`]: a malformed request, an unknown clip, frame or tag, an infeasible path
/// segment, a source that does not match the database, a cancel or a failed measurement.
#[tracing::instrument(target = "regia_animation", name = "motion_synthesis", skip_all, fields(points = request.path.len(), poses = request.poses.len()))]
pub fn synthesize(
    source: &SynthSource<'_>,
    request: &SynthRequest,
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<SynthResult, SynthError> {
    let db = source.database;
    let settings = check_settings(&request.settings)?;
    check_source(source)?;
    let path = &request.path;
    check_path(path)?;
    let rate = db.schema().sample_rate;
    let duration = path[path.len() - 1].time;
    let raw_frames = f64::from(duration) * f64::from(rate);
    if !raw_frames.is_finite() || raw_frames > SYNTH_MAX_FRAMES as f64 {
        return Err(SynthError::BadRequest(format!(
            "output length ({duration} s at {rate} Hz) exceeds the {SYNTH_MAX_FRAMES}-frame synthesis limit"
        )));
    }
    let frames = ((duration * rate - 1e-3).ceil().max(0.0) as usize) + 1;
    if frames > SYNTH_MAX_FRAMES {
        return Err(SynthError::BadRequest(format!(
            "output length {frames} frames ({duration} s at {rate} Hz) exceeds the {SYNTH_MAX_FRAMES}-frame synthesis limit"
        )));
    }
    let horizon = db
        .schema()
        .trajectory_times
        .iter()
        .copied()
        .fold(0.0f32, f32::max);
    let raw_horizon = f64::from(horizon) * f64::from(rate);
    if !raw_horizon.is_finite() || raw_horizon > SYNTH_MAX_FRAMES as f64 {
        return Err(SynthError::BadRequest(format!(
            "trajectory horizon ({horizon} s at {rate} Hz) exceeds the {SYNTH_MAX_FRAMES}-frame synthesis limit"
        )));
    }
    let horizon_frames = raw_horizon.ceil().max(0.0) as usize;
    let top_speed = db
        .clip_speeds()
        .iter()
        .copied()
        .filter(|s| s.is_finite())
        .fold(0.0f32, f32::max);
    for (segment, pair) in path.windows(2).enumerate() {
        let speed = pair[0].position.distance(pair[1].position) / (pair[1].time - pair[0].time);
        if speed > top_speed * (1.0 + settings.speed_margin) + 1e-4 {
            return Err(SynthError::Infeasible {
                segment,
                speed,
                top_speed,
            });
        }
    }
    let poses = resolve_poses(db, &request.poses, duration, rate, frames)?;

    let mut poser = Poser::new(source);
    let table = frame_table(&mut poser);
    let reference = reference(path, rate, frames + horizon_frames + 2);
    let median_pose = median_pose_nn(db);
    // The scale jump and key-pose costs are measured in: the median pose distance, or for a
    // database whose frames all have exact twins (static or repeated clips), its median jump cost.
    let pose_scale = if median_pose > 1e-6 {
        median_pose
    } else {
        db.median_jump_cost()
    };
    let mut search = Search {
        db,
        settings,
        table: &table,
        reference: &reference,
        poses: &poses,
        rate,
        median_pose: pose_scale,
        median_jump: db.median_jump_cost(),
        threshold: settings.pose_threshold * pose_scale,
        seed: request.seed,
        expanded: 0,
    };

    // ---- Beam search over decision points.
    let interval = ((settings.decision_interval * rate).round() as usize).max(1);
    let mut arena: Vec<Choice> = Vec::new();
    let start_yaw = path[0]
        .facing
        .unwrap_or(reference.yaw.first().copied().unwrap_or(0.0));
    let mut beam: Vec<State> = Vec::new();
    let mut at = 0usize;
    while at < frames {
        let count = interval.min(frames - at);
        let mut children: Vec<State> = Vec::new();
        let parents: Vec<Option<State>> = if beam.is_empty() {
            vec![None]
        } else {
            beam.iter().copied().map(Some).collect()
        };
        for parent in parents {
            let (position, yaw, current) = match parent {
                Some(s) => (s.position, s.yaw, Some(s.frame)),
                None => (path[0].position, start_yaw, None),
            };
            let base = parent.map_or(0.0, |s| s.cost);
            if let Some(state) = parent {
                // Keep playing; the path-ahead term compares the playing frame's own path.
                let trajectory = search.trajectory(at, position, yaw);
                let ahead = db
                    .query_from_frame(state.frame, &trajectory)
                    .ok()
                    .and_then(|q| db.normalize(&q).ok())
                    .and_then(|n| path_part(db, &n, state.frame))
                    .unwrap_or(0.0);
                let mut child = state;
                child.cost +=
                    settings.lookahead_weight * ahead / search.median_jump.max(1e-6) * count as f32 / rate;
                child.tie = tie_break(search.seed, at as u64, state.frame as u64);
                children.push(search.rollout(child, at, count));
            }
            for (frame, pose_cost, ahead) in search.candidates(at, current, position, yaw) {
                let jump = if current.is_some() {
                    settings.transition_cost + settings.transition_pose_weight * pose_cost / pose_scale
                } else {
                    0.0
                };
                let lookahead =
                    settings.lookahead_weight * ahead / search.median_jump.max(1e-6) * count as f32 / rate;
                arena.push(Choice {
                    prev: parent.and_then(|s| s.trail),
                    at: at as u32,
                    frame: frame as u32,
                    pose_cost,
                });
                let child = State {
                    frame,
                    position,
                    yaw,
                    cost: base + jump + lookahead,
                    trail: Some((arena.len() - 1) as u32),
                    tie: tie_break(search.seed, at as u64, (frame as u64) | (1 << 40)),
                    jumped_at: current.map(|_| at),
                };
                children.push(search.rollout(child, at, count));
            }
        }
        children.sort_by(|a, b| a.cost.total_cmp(&b.cost).then(a.tie.cmp(&b.tie)));
        let next_at = at + count;
        // While a key pose is pending, half the beam goes to the cheapest states that reach it on
        // time by playing on: an arrival pays its jump at once and its payoff only at the key pose,
        // so ranking by cost alone would prune it first.
        let reserve = if search.pending(next_at) {
            (settings.beam_width / 2).max(1)
        } else {
            0
        };
        let mut kept: Vec<State> = Vec::with_capacity(settings.beam_width);
        for child in children.iter().filter(|c| search.on_track(c, next_at)) {
            if kept.len() == reserve {
                break;
            }
            if !kept.iter().any(|k| k.frame == child.frame) {
                kept.push(*child);
            }
        }
        for child in &children {
            if kept.len() == settings.beam_width {
                break;
            }
            if !kept.iter().any(|k| k.frame == child.frame) {
                kept.push(*child);
            }
        }
        kept.sort_by(|a, b| a.cost.total_cmp(&b.cost).then(a.tie.cmp(&b.tie)));
        beam = kept;
        at = next_at;
        if !progress(0.8 * at as f32 / frames as f32) {
            return Err(SynthError::Cancelled);
        }
    }
    let best = beam
        .first()
        .copied()
        .ok_or_else(|| SynthError::BadRequest("the database offered no frame to start from".into()))?;

    // ---- The winning frame sequence.
    let mut choices = Vec::new();
    let mut cursor = best.trail;
    while let Some(index) = cursor {
        let choice = arena[index as usize];
        choices.push(choice);
        cursor = choice.prev;
    }
    choices.reverse();
    let mut source_frames = Vec::with_capacity(frames);
    let mut jumps_at = vec![None; frames];
    let mut next_choice = 0;
    let mut current = choices.first().map_or(0, |c| c.frame as usize);
    for (k, jump) in jumps_at.iter_mut().enumerate() {
        if let Some(choice) = choices.get(next_choice).filter(|c| c.at as usize == k) {
            *jump = Some(*choice);
            current = choice.frame as usize;
            next_choice += 1;
        } else if k > 0 {
            current = table.next[current].unwrap_or(current);
        }
        source_frames.push(current);
    }
    if !progress(0.85) {
        return Err(SynthError::Cancelled);
    }

    // ---- Ground motion from the clips' root motion.
    let mut ground: Vec<(Vec2, f32)> = Vec::with_capacity(frames);
    let (mut position, mut yaw) = (path[0].position, start_yaw);
    for (k, &frame) in source_frames.iter().enumerate() {
        ground.push((position, yaw));
        // The shown frame's root motion carries the ground to the next keyed frame (a held
        // clip end does not move).
        if k + 1 < frames && table.next[frame].is_some() {
            let (delta, turn) = table.step[frame];
            position += rot2(yaw, delta);
            yaw = wrap_angle(yaw + turn);
        }
    }
    let times: Vec<f32> = (0..frames).map(|k| (k as f32 / rate).min(duration)).collect();
    let search_errors: Vec<f32> = path
        .iter()
        .map(|p| interp_ground(&ground, &times, p.time).0.distance(p.position))
        .collect();

    // ---- Yaw warp: exact facing where a point gives one.
    // Every path point is a knot: one that gives a facing carries its error, the others carry
    // zero, so a correction ramps in over the segment before the point and out after it.
    // Keep `ground` unwarped so interior path times evaluate the yaw warp corner directly.
    let yaw_knots: Vec<(f32, f32)> = if path.iter().any(|p| p.facing.is_some()) {
        path.iter()
            .map(|p| {
                let error = p
                    .facing
                    .map_or(0.0, |f| wrap_angle(f - interp_ground(&ground, &times, p.time).1));
                (p.time, error)
            })
            .collect()
    } else {
        Vec::new()
    };

    // ---- Poses: sample, make the root relative to its ground, inertialize the jumps.
    let skeleton = source.skeleton;
    let root = db.schema().root_joint as usize;
    let forward = db.schema().forward;
    let root_parent = skeleton.parent_of(root);
    let mut poses_rel: Vec<Pose> = Vec::with_capacity(frames);
    let mut inertializer = Inertializer::default();
    let mut sampled = poser.bind.clone();
    let mut extra = poser.bind.clone();
    let dt = 1.0 / rate;
    for (k, (&frame, jump)) in source_frames.iter().zip(&jumps_at).enumerate() {
        poser.sample_frame(frame, &mut sampled);
        relative_root(&mut poser, &mut sampled, root, root_parent, forward);
        if let Some(choice) = jump.filter(|_| k > 0) {
            // The pose the previous segment would have shown now.
            let continued = table.next[source_frames[k - 1]].unwrap_or(source_frames[k - 1]);
            poser.sample_frame(continued, &mut extra);
            relative_root(&mut poser, &mut extra, root, root_parent, forward);
            inertializer.advance(dt);
            inertializer.apply(&mut extra);
            let mut target_prev = poser.bind.clone();
            let before = table.prev[choice.frame as usize].unwrap_or(choice.frame as usize);
            poser.sample_frame(before, &mut target_prev);
            relative_root(&mut poser, &mut target_prev, root, root_parent, forward);
            inertializer.start(
                DecayMethod::Quintic,
                settings.blend_time,
                Switch {
                    source: &extra,
                    source_prev: poses_rel.last(),
                    target: &sampled,
                    target_prev: Some(&target_prev),
                    dt,
                },
            );
        } else if k > 0 {
            inertializer.advance(dt);
        }
        inertializer.apply(&mut sampled);
        poses_rel.push(sampled.clone());
    }

    // Build the strictly increasing clip timeline: every database sample time plus every path
    // point time, so interior translation and facing corners get exact root keys before foot
    // locking runs.
    let mut clip_times: Vec<f32> = Vec::with_capacity(times.len() + path.len());
    for &t in &times {
        if clip_times.last().is_none_or(|&prev| t > prev) {
            clip_times.push(t);
        }
    }
    clip_times.extend(path.iter().map(|p| p.time));
    clip_times.sort_by(f32::total_cmp);
    clip_times.dedup();

    // Relative root -> world root on the yaw-warped ground, at every clip key time.
    let planted = planted_labels(db, &source_frames);
    let feet_count = db.schema().feet.len();
    let mut clip_poses: Vec<Pose> = Vec::with_capacity(clip_times.len());
    let mut clip_root_xz: Vec<Vec2> = Vec::with_capacity(clip_times.len());
    let mut clip_planted: Vec<Vec<bool>> = Vec::with_capacity(clip_times.len());
    for &t in &clip_times {
        let (i, j, u) = interp_index(&times, t);
        let mut pose = if u == 0.0 {
            poses_rel[i].clone()
        } else {
            let mut p = lerp_pose(&poses_rel[i], &poses_rel[j], u);
            relative_root(&mut poser, &mut p, root, root_parent, forward);
            p
        };
        let (p_unwarped, y_unwarped) = interp_ground(&ground, &times, t);
        let y_warped = wrap_angle(y_unwarped + knots_at(&yaw_knots, t, 0.0));
        place_root(
            &mut poser,
            &mut pose,
            root,
            root_parent,
            ground_matrix(p_unwarped, y_warped),
        );
        let m = poser.root_matrix(&pose);
        clip_root_xz.push(Vec2::new(m.w_axis.x, m.w_axis.z));
        clip_poses.push(pose);
        let foot_down = if u == 0.0 {
            planted[i].clone()
        } else {
            (0..feet_count)
                .map(|f| {
                    planted[i].get(f).copied().unwrap_or(false) && planted[j].get(f).copied().unwrap_or(false)
                })
                .collect()
        };
        clip_planted.push(foot_down);
    }
    if !progress(0.9) {
        return Err(SynthError::Cancelled);
    }

    // ---- Root warp: spread each path point's residual so the root hits it exactly.
    let residuals: Vec<(f32, Vec2)> = path
        .iter()
        .map(|p| {
            (
                p.time,
                p.position - interp_vec2(&clip_root_xz, &clip_times, p.time),
            )
        })
        .collect();
    for (&t, pose) in clip_times.iter().zip(&mut clip_poses) {
        let c = knots_at(&residuals, t, Vec2::ZERO);
        shift_root(&mut poser, pose, root, root_parent, Vec3::new(c.x, 0.0, c.y));
    }

    // ---- Foot lock (runs after both yaw and translation warps on the full key timeline).
    if settings.foot_lock {
        lock_feet(
            skeleton,
            db,
            &mut clip_poses,
            &clip_times,
            &clip_planted,
            settings.foot_release,
            rate,
        );
    }
    if !progress(0.95) {
        return Err(SynthError::Cancelled);
    }

    // ---- Assemble the clip.
    let mut clip = assemble(&request.name, skeleton, &clip_poses, &clip_times, duration);
    clip.sample_rate = rate;

    // ---- Measure.
    let mut max_path_error = 0.0f32;
    let mut pose = poser.bind.clone();
    for p in path {
        pose.clone_from(&poser.bind);
        clip.sample_pose(p.time, &mut pose);
        let m = poser.root_matrix(&pose);
        max_path_error = max_path_error.max(Vec2::new(m.w_axis.x, m.w_axis.z).distance(p.position));
    }
    let mut max_facing_error = 0.0f32;
    for p in path {
        if let Some(f) = p.facing {
            pose.clone_from(&poser.bind);
            clip.sample_pose(p.time, &mut pose);
            let m = poser.root_matrix(&pose);
            let (_, y) = ground_of(&m, forward);
            max_facing_error = max_facing_error.max(wrap_angle(f - y).abs());
        }
    }
    let skate = foot_skate(skeleton, &clip, &db.schema().feet, &planted, rate);
    let key_times: Vec<f32> = poses.iter().map(|p| times[p.at.min(frames - 1)]).collect();
    let key_rows = if key_times.is_empty() {
        Vec::new()
    } else {
        clip_features_at(source, &clip, &key_times)?
    };
    let key_poses = poses
        .iter()
        .zip(&key_rows)
        .map(|(p, row)| {
            key_result(
                db,
                p,
                row,
                times[p.at.min(frames - 1)],
                source_frames[p.at.min(frames - 1)],
                pose_scale,
            )
        })
        .collect();
    let transition_list: Vec<SynthTransition> = choices
        .iter()
        .map(|c| {
            let at = c.at as usize;
            let from_clip = (at > 0)
                .then(|| db.frame(source_frames[at - 1]))
                .flatten()
                .and_then(|f| db.clips().get(f.clip))
                .map(|r| r.name.clone());
            let to = db.frame(c.frame as usize);
            SynthTransition {
                time: times[at.min(frames - 1)],
                from_clip,
                to_clip: to
                    .and_then(|f| db.clips().get(f.clip))
                    .map_or_else(String::new, |r| r.name.clone()),
                to_time: to.map_or(0.0, |f| f.time),
                pose_cost: c.pose_cost,
            }
        })
        .collect();
    let report = SynthReport {
        duration,
        frames,
        sample_rate: rate,
        max_path_error,
        max_search_path_error: search_errors.iter().copied().fold(0.0, f32::max),
        mean_search_path_error: search_errors.iter().sum::<f32>() / search_errors.len().max(1) as f32,
        max_facing_error,
        contacts: skate.contacts,
        foot_skate_mean_cm: skate.mean_cm,
        foot_skate_max_cm: skate.max_cm,
        transitions: transition_list.len().saturating_sub(1),
        transition_list,
        cost: best.cost,
        median_pose_nn: median_pose,
        pose_threshold: search.threshold,
        top_speed,
        key_poses,
        states_expanded: search.expanded,
    };
    if !progress(1.0) {
        return Err(SynthError::Cancelled);
    }
    Ok(SynthResult {
        clip,
        report,
        source_frames,
        planted,
    })
}

// ---- Checks ------------------------------------------------------------------------------------

fn check_settings(settings: &SynthSettings) -> Result<SynthSettings, SynthError> {
    let s = *settings;
    if !(1..=SYNTH_MAX_BEAM).contains(&s.beam_width) {
        return Err(SynthError::BadRequest(format!(
            "beam_width {} is not 1 to {SYNTH_MAX_BEAM}",
            s.beam_width
        )));
    }
    if !(1..=SYNTH_MAX_BEAM).contains(&s.candidates) {
        return Err(SynthError::BadRequest(format!(
            "candidates {} is not 1 to {SYNTH_MAX_BEAM}",
            s.candidates
        )));
    }
    for (name, value, max) in [
        ("decision_interval", s.decision_interval, 10.0),
        ("transition_cost", s.transition_cost, 1000.0),
        ("transition_pose_weight", s.transition_pose_weight, 1000.0),
        ("pose_threshold", s.pose_threshold, 1.0e6),
        ("position_weight", s.position_weight, 1000.0),
        ("facing_weight", s.facing_weight, 1000.0),
        ("key_pose_weight", s.key_pose_weight, 1000.0),
        ("key_pose_lookahead", s.key_pose_lookahead, 10.0),
        ("lookahead_weight", s.lookahead_weight, 1000.0),
        ("blend_time", s.blend_time, 5.0),
        ("foot_release", s.foot_release, 5.0),
        ("speed_margin", s.speed_margin, 10.0),
    ] {
        if !value.is_finite() || !(0.0..=max).contains(&value) {
            return Err(SynthError::BadRequest(format!(
                "{name} {value} is not 0 to {max}"
            )));
        }
    }
    Ok(s)
}

fn check_source(source: &SynthSource<'_>) -> Result<(), SynthError> {
    let db = source.database;
    let needed = db.clips().iter().map(|c| c.source + 1).max().unwrap_or(0);
    if source.clips.len() < needed {
        return Err(SynthError::SourceMismatch(format!(
            "the database samples {needed} clips, {} given",
            source.clips.len()
        )));
    }
    let joints = source.skeleton.len();
    let schema = db.schema();
    let bad = std::iter::once(schema.root_joint)
        .chain(schema.feet.iter().copied())
        .chain(schema.pose_joints.iter().map(|j| j.joint))
        .find(|&j| j as usize >= joints);
    if let Some(joint) = bad {
        return Err(SynthError::SourceMismatch(format!(
            "joint {joint} is not in the {joints}-joint skeleton"
        )));
    }
    if db.is_empty() || !(schema.sample_rate.is_finite() && schema.sample_rate > 0.0) {
        return Err(SynthError::SourceMismatch("the database has no frames".into()));
    }
    Ok(())
}

fn check_path(path: &[PathPoint]) -> Result<(), SynthError> {
    if path.len() < 2 {
        return Err(SynthError::BadRequest(format!(
            "the path needs at least two points, {} given",
            path.len()
        )));
    }
    if path.len() > SYNTH_MAX_PATH_POINTS {
        return Err(SynthError::BadRequest(format!(
            "the path has {} points; at most {SYNTH_MAX_PATH_POINTS}",
            path.len()
        )));
    }
    for (index, point) in path.iter().enumerate() {
        let bad = |reason: &str| SynthError::BadPath {
            index,
            reason: reason.into(),
        };
        if !point.time.is_finite() || !point.position.is_finite() {
            return Err(bad("time and position must be finite"));
        }
        if point.facing.is_some_and(|f| !f.is_finite()) {
            return Err(bad("facing must be finite"));
        }
        if index == 0 && point.time != 0.0 {
            return Err(bad("the first point must be at time 0"));
        }
        if index > 0 && point.time <= path[index - 1].time {
            return Err(bad("times must strictly increase"));
        }
        if point.time > SYNTH_MAX_DURATION {
            return Err(bad("the path is longer than SYNTH_MAX_DURATION"));
        }
    }
    Ok(())
}

fn resolve_poses(
    db: &MotionDatabase,
    poses: &[KeyPose],
    duration: f32,
    rate: f32,
    frames: usize,
) -> Result<Vec<ResolvedPose>, SynthError> {
    if poses.len() > SYNTH_MAX_KEY_POSES {
        return Err(SynthError::BadRequest(format!(
            "{} key poses; at most {SYNTH_MAX_KEY_POSES}",
            poses.len()
        )));
    }
    poses
        .iter()
        .enumerate()
        .map(|(index, pose)| {
            if !pose.time.is_finite() || pose.time < 0.0 || pose.time > duration + 1e-4 {
                return Err(SynthError::BadRequest(format!(
                    "key pose {index} at {} s is outside the path (0 to {duration} s)",
                    pose.time
                )));
            }
            let at = ((pose.time * rate).round() as usize).min(frames - 1);
            match &pose.target {
                KeyPoseTarget::Frame { clip, frame } => {
                    let range = db
                        .clips()
                        .iter()
                        .find(|c| &c.name == clip && !c.mirrored)
                        .or_else(|| db.clips().iter().find(|c| &c.name == clip))
                        .ok_or_else(|| SynthError::UnknownClip {
                            index,
                            clip: clip.clone(),
                        })?;
                    if *frame >= range.frames {
                        return Err(SynthError::BadFrame {
                            index,
                            frame: *frame,
                            frames: range.frames,
                        });
                    }
                    Ok(ResolvedPose {
                        at,
                        target: PoseGoal::Frame(range.start + frame),
                        label: format!("{clip}#{frame}"),
                    })
                }
                KeyPoseTarget::Tag(tag) => {
                    let unknown = || SynthError::UnknownTag {
                        index,
                        tag: tag.clone(),
                    };
                    let mask = db.tag_table().mask(&[tag.as_str()]).map_err(|_| unknown())?;
                    let any = (0..db.len()).any(|f| {
                        db.frame_meta(f)
                            .is_some_and(|m| m.is_target() && m.tags & mask == mask)
                    });
                    if !any {
                        return Err(unknown());
                    }
                    Ok(ResolvedPose {
                        at,
                        target: PoseGoal::Tag(mask),
                        label: format!("tag:{tag}"),
                    })
                }
            }
        })
        .collect()
}

fn key_result(
    db: &MotionDatabase,
    pose: &ResolvedPose,
    row: &[f32],
    time: f32,
    shown: usize,
    pose_scale: f32,
) -> KeyPoseResult {
    match pose.target {
        PoseGoal::Frame(target) => {
            let distance = pose_part(db, row, target).unwrap_or(f32::INFINITY);
            KeyPoseResult {
                time,
                target: pose.label.clone(),
                pose_distance: distance,
                tag_present: None,
                reached: distance == 0.0 || distance < pose_scale,
            }
        }
        PoseGoal::Tag(mask) => {
            let distance = (0..db.len())
                .filter(|&f| db.frame_meta(f).is_some_and(|m| m.tags & mask == mask))
                .filter_map(|f| pose_part(db, row, f))
                .fold(f32::INFINITY, f32::min);
            let present = db.frame_meta(shown).is_some_and(|m| m.tags & mask == mask);
            KeyPoseResult {
                time,
                target: pose.label.clone(),
                pose_distance: distance,
                tag_present: Some(present),
                reached: present,
            }
        }
    }
}

// ---- Post --------------------------------------------------------------------------------------

fn interp_index(times: &[f32], time: f32) -> (usize, usize, f32) {
    if times.is_empty() {
        return (0, 0, 0.0);
    }
    let last = times.len() - 1;
    if time <= times[0] {
        return (0, 0, 0.0);
    }
    if time >= times[last] {
        return (last, last, 0.0);
    }
    let i = times.partition_point(|&t| t <= time).max(1) - 1;
    let j = (i + 1).min(last);
    let span = times[j] - times[i];
    let u = if span > 0.0 { (time - times[i]) / span } else { 0.0 };
    (i, j, u)
}

fn interp_ground(ground: &[(Vec2, f32)], times: &[f32], time: f32) -> (Vec2, f32) {
    let (i, j, u) = interp_index(times, time);
    let (a, b) = (ground[i], ground[j]);
    (a.0.lerp(b.0, u), wrap_angle(a.1 + wrap_angle(b.1 - a.1) * u))
}

fn interp_vec2(values: &[Vec2], times: &[f32], time: f32) -> Vec2 {
    let (i, j, u) = interp_index(times, time);
    values[i].lerp(values[j], u)
}

fn lerp_pose(a: &Pose, b: &Pose, u: f32) -> Pose {
    let mut out = a.clone();
    for ((dst, &ta), &tb) in out
        .translations
        .iter_mut()
        .zip(&a.translations)
        .zip(&b.translations)
    {
        *dst = ta.lerp(tb, u);
    }
    for ((dst, &ra), &rb) in out.rotations.iter_mut().zip(&a.rotations).zip(&b.rotations) {
        *dst = regia_core::math::det_slerp(ra, rb, u);
    }
    for ((dst, &sa), &sb) in out.scales.iter_mut().zip(&a.scales).zip(&b.scales) {
        *dst = sa.lerp(sb, u);
    }
    out
}

/// Object-space matrix of `joint`'s parent in `pose` (identity for none).
fn parent_matrix(poser: &mut Poser<'_>, pose: &Pose, parent: Option<usize>) -> Mat4 {
    match parent {
        Some(p) => {
            poser.source.skeleton.globals_into(pose, None, &mut poser.globals);
            poser.globals.get(p).copied().unwrap_or(Mat4::IDENTITY)
        }
        None => Mat4::IDENTITY,
    }
}

fn set_local(pose: &mut Pose, joint: usize, local: Mat4) {
    let (scale, rotation, translation) = local.to_scale_rotation_translation();
    if joint < pose.len() && translation.is_finite() && rotation.is_finite() && scale.is_finite() {
        pose.translations[joint] = translation;
        pose.rotations[joint] = rotation.normalize();
        pose.scales[joint] = scale;
    }
}

fn local_matrix(pose: &Pose, joint: usize) -> Mat4 {
    if joint >= pose.len() {
        return Mat4::IDENTITY;
    }
    Mat4::from_scale_rotation_translation(
        pose.scales[joint],
        pose.rotations[joint],
        pose.translations[joint],
    )
}

/// Replace the root's local transform by the one it has relative to its own ground point (so
/// poses from different clips share one space).
fn relative_root(poser: &mut Poser<'_>, pose: &mut Pose, root: usize, parent: Option<usize>, forward: Vec3) {
    let parent_m = parent_matrix(poser, pose, parent);
    let object = parent_m * local_matrix(pose, root);
    let (p, y) = ground_of(&object, forward);
    let relative = ground_matrix(p, y).inverse() * object;
    set_local(pose, root, parent_m.inverse() * relative);
}

/// Put a relative root on the world ground `ground`.
fn place_root(poser: &mut Poser<'_>, pose: &mut Pose, root: usize, parent: Option<usize>, ground: Mat4) {
    let parent_m = parent_matrix(poser, pose, parent);
    let object = ground * parent_m * local_matrix(pose, root);
    set_local(pose, root, parent_m.inverse() * object);
}

/// Move the root by `offset` in object space.
fn shift_root(poser: &mut Poser<'_>, pose: &mut Pose, root: usize, parent: Option<usize>, offset: Vec3) {
    let parent_m = parent_matrix(poser, pose, parent);
    let object = Mat4::from_translation(offset) * parent_m * local_matrix(pose, root);
    set_local(pose, root, parent_m.inverse() * object);
}

/// Per keyed frame, per foot: planted. The database's contact labels when it has them, else
/// labels derived from the shown frames' foot features (height above the lowest, speed) with
/// the default thresholds.
fn planted_labels(db: &MotionDatabase, frames: &[usize]) -> Vec<Vec<bool>> {
    let feet = db.schema().feet.len();
    if db.schema().contacts.is_some() {
        return frames
            .iter()
            .map(|&f| db.contacts(f).unwrap_or_else(|| vec![false; feet]))
            .collect();
    }
    let positions = db.schema().group_range(FeatureGroup::FootPosition);
    let velocities = db.schema().group_range(FeatureGroup::FootVelocity);
    let per_foot: Vec<Vec<bool>> = (0..feet)
        .map(|foot| {
            let heights: Vec<f32> = frames
                .iter()
                .map(|&f| {
                    db.raw_features(f)
                        .and_then(|r| r.get(positions.start + 3 * foot + 1).copied())
                        .unwrap_or(0.0)
                })
                .collect();
            let low = heights.iter().copied().fold(f32::INFINITY, f32::min);
            let heights: Vec<f32> = heights.iter().map(|h| h - low).collect();
            let speeds: Vec<f32> = frames
                .iter()
                .map(|&f| {
                    db.raw_features(f)
                        .and_then(|r| r.get(velocities.start + 3 * foot..velocities.start + 3 * foot + 3))
                        .map_or(0.0, |v| Vec3::new(v[0], v[1], v[2]).length())
                })
                .collect();
            label_contacts(&heights, &speeds, false, &ContactSettings::default())
        })
        .collect();
    (0..frames.len())
        .map(|k| {
            per_foot
                .iter()
                .map(|f| f.get(k).copied().unwrap_or(false))
                .collect()
        })
        .collect()
}

/// Pin each planted foot where it touched down; release over `release` seconds.
fn lock_feet(
    skeleton: &Skeleton,
    db: &MotionDatabase,
    poses: &mut [Pose],
    times: &[f32],
    planted: &[Vec<bool>],
    release: f32,
    rate: f32,
) {
    let root = db.schema().root_joint as usize;
    let release_secs = (release * rate).round().max(1.0) / rate;
    let mut globals = Vec::new();
    for (foot_index, &foot) in db.schema().feet.iter().enumerate() {
        let foot = foot as usize;
        let Some(parent) = skeleton.parent_of(foot) else {
            continue;
        };
        let chain = skeleton
            .parent_of(parent)
            .filter(|&g| g != root && parent != root)
            .map(|g| IkChain {
                root: g as u32,
                mid: parent as u32,
                tip: foot as u32,
            });
        let mut pin: Option<Vec3> = None;
        // The offset from the animated foot to the last pin, released over time (seconds).
        let mut released: Option<(Vec3, f32)> = None;
        for (k, pose) in poses.iter_mut().enumerate() {
            skeleton.globals_into(pose, None, &mut globals);
            let Some(animated) = globals.get(foot).map(|m| m.w_axis.truncate()) else {
                continue;
            };
            let down = planted
                .get(k)
                .and_then(|p| p.get(foot_index))
                .copied()
                .unwrap_or(false);
            let dt = if k > 0 {
                (times[k] - times[k - 1]).max(0.0)
            } else {
                1.0 / rate
            };
            let target = if down {
                let at = *pin.get_or_insert(animated);
                released = None;
                Some(Vec3::new(at.x, animated.y, at.z))
            } else {
                if let Some(at) = pin.take() {
                    released = Some((Vec3::new(at.x, animated.y, at.z) - animated, 0.0));
                }
                match released.as_mut() {
                    Some((offset, elapsed)) => {
                        *elapsed += dt;
                        let u = (*elapsed / release_secs).min(1.0);
                        let s = u * u * (3.0 - 2.0 * u);
                        let target = animated + *offset * (1.0 - s);
                        if u >= 1.0 {
                            released = None;
                        }
                        Some(target)
                    }
                    None => None,
                }
            };
            let Some(target) = target else { continue };
            match chain {
                Some(chain) => solve_two_bone_into(skeleton, pose, &chain, target, None, 1.0, &mut globals),
                None => {
                    let parent_m = globals.get(parent).copied().unwrap_or(Mat4::IDENTITY);
                    let local = parent_m.inverse().transform_point3(target);
                    if local.is_finite() {
                        pose.translations[foot] = local;
                    }
                }
            }
        }
    }
}

fn assemble(
    name: &str,
    skeleton: &Skeleton,
    poses: &[Pose],
    key_times: &[f32],
    duration: f32,
) -> AnimationClip {
    let mut clip = AnimationClip::empty(name, duration);
    for joint in 0..skeleton.len() {
        let translations: Vec<Vec3> = poses.iter().map(|p| p.translations[joint]).collect();
        let rotations: Vec<Quat> = poses.iter().map(|p| p.rotations[joint]).collect();
        let scales: Vec<Vec3> = poses.iter().map(|p| p.scales[joint]).collect();
        let scale_curve = match scales.first() {
            Some(&first) if scales.iter().all(|s| *s == first) => TrackCurve::Static(first),
            _ => TrackCurve::Animated {
                times: key_times.to_vec(),
                values: scales,
                exact_rotation: false,
            },
        };
        clip.tracks.push(JointTrack {
            joint: joint as u32,
            translations: TrackCurve::Animated {
                times: key_times.to_vec(),
                values: translations,
                exact_rotation: false,
            },
            rotations: TrackCurve::Animated {
                times: key_times.to_vec(),
                values: rotations,
                exact_rotation: true,
            },
            scales: scale_curve,
        });
    }
    clip
}
