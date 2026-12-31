// SPDX-License-Identifier: MPL-2.0
//! Video motion capture: from the 2D body keypoints of one camera to an animation clip.
//!
//! An offline, editor-only pipeline in stages that pass plain data, no files, to each other:
//!
//! 1. [`source`]: a [`PoseSource`] gives the keypoints of each frame. [`keypoints_json`] reads them
//!    from a file any detector can write; `detector` (feature `mocap_detector`) finds them in a
//!    video with a network the user supplies.
//! 2. [`track`]: people are followed from frame to frame and one is chosen.
//! 3. [`lift`]: known bone lengths turn the 2D points into a 3D pose per frame, standing on the
//!    ground. [`lift_net`] is the same step as a small network, for users with their own weights.
//! 4. [`refine`]: short gaps are filled, long ones reported, the motion smoothed and planted feet
//!    held in place.
//! 5. [`bake`]: the motion is turned to face −z, started at the origin and written as an ordinary
//!    clip on a plain humanoid skeleton, which the retargeter then moves to any character.
//!
//! [`import`] runs all stages and writes the cooked clips. Everything happens on this machine;
//! nothing is sent anywhere.
//!
//! Limits: one fixed camera without strong lens distortion, a flat floor, no fingers or face.

pub mod bake;
pub mod body;
#[cfg(feature = "mocap_detector")]
pub mod detector;
pub mod import;
pub mod keypoints_json;
pub mod lift;
pub mod lift_net;
pub mod limbs;
mod linalg;
pub mod refine;
pub mod source;
pub mod synthetic;
pub mod torso;
pub mod track;
pub mod weights;

use regia_animation::{AnimationClip, Skeleton};

pub use body::Body;
pub use keypoints_json::KeypointFile;
pub use lift::{LiftedFrame, LiftedTrack, Lifter};
pub use lift_net::LiftNet;
pub use refine::Gap;
pub use source::{PoseSource, SourceInfo};
pub use track::PersonChoice;
pub use weights::WeightsManifest;

/// Why a capture could not be turned into a clip.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum MocapError {
    /// The caller stopped the work.
    #[error("cancelled")]
    Cancelled,
    /// The keypoint file is not valid JSON of the expected shape.
    #[error("keypoint file: {0}")]
    Json(String),
    /// The keypoint file has a version this build does not read.
    #[error("keypoint file version {found} is not supported (this build reads up to {supported})")]
    Version {
        /// The file's version.
        found: u32,
        /// The newest version this build reads.
        supported: u32,
    },
    /// The file states a keypoint layout other than the 17 body points.
    #[error("keypoint layout: {0}")]
    Layout(String),
    /// A person does not have exactly the points of the layout.
    #[error("keypoint count: {0}")]
    Count(String),
    /// A coordinate or confidence is not a finite number.
    #[error("not a finite number: {0}")]
    NonFinite(String),
    /// A coordinate or confidence is out of range, or an id is used twice.
    #[error("bad keypoint: {0}")]
    Keypoint(String),
    /// Frame times are out of range or not increasing.
    #[error("bad frame time: {0}")]
    Time(String),
    /// The image size or focal length is not usable.
    #[error("camera: {0}")]
    Camera(String),
    /// The input is over a size limit.
    #[error("too large: {0}")]
    Limit(String),
    /// There is no frame or nobody in any frame.
    #[error("nothing to import: {0}")]
    Empty(String),
    /// The chosen person does not exist.
    #[error("person: {0}")]
    Person(String),
    /// The performer's height or skeleton, or another setting, is not usable.
    #[error("performer: {0}")]
    Performer(String),
    /// A setting is out of range.
    #[error("setting: {0}")]
    Setting(String),
    /// The chosen person is seen too briefly or too incompletely for a motion.
    #[error("no motion: {0}")]
    NoMotion(String),
    /// The motion does not fit the target character.
    #[error("retarget: {0}")]
    Retarget(String),
    /// A network weight file is missing, altered, unlisted or not allowed.
    #[error("weights: {0}")]
    Weights(String),
    /// The keypoint detector failed or is not part of this build.
    #[error("detector: {0}")]
    Detector(String),
    /// The video cannot be opened or decoded.
    #[error("video: {0}")]
    Video(String),
    /// A file cannot be read or written.
    #[error("{0}")]
    Io(String),
}

impl MocapError {
    /// Every code [`MocapError::code`] returns.
    pub const CODES: [&'static str; 20] = [
        "mocap_cancelled",
        "mocap_json",
        "mocap_version",
        "mocap_layout",
        "mocap_count",
        "mocap_non_finite",
        "mocap_keypoint",
        "mocap_time",
        "mocap_camera",
        "mocap_limit",
        "mocap_empty",
        "mocap_person",
        "mocap_performer",
        "mocap_setting",
        "mocap_no_motion",
        "mocap_retarget",
        "mocap_weights",
        "mocap_detector",
        "mocap_video",
        "mocap_io",
    ];

    /// The stable code of this error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        let index = match self {
            Self::Cancelled => 0,
            Self::Json(_) => 1,
            Self::Version { .. } => 2,
            Self::Layout(_) => 3,
            Self::Count(_) => 4,
            Self::NonFinite(_) => 5,
            Self::Keypoint(_) => 6,
            Self::Time(_) => 7,
            Self::Camera(_) => 8,
            Self::Limit(_) => 9,
            Self::Empty(_) => 10,
            Self::Person(_) => 11,
            Self::Performer(_) => 12,
            Self::Setting(_) => 13,
            Self::NoMotion(_) => 14,
            Self::Retarget(_) => 15,
            Self::Weights(_) => 16,
            Self::Detector(_) => 17,
            Self::Video(_) => 18,
            Self::Io(_) => 19,
        };
        Self::CODES[index]
    }
}

/// How the stages work.
#[derive(Clone, Debug, PartialEq)]
pub struct MocapSettings {
    /// The performer's bone lengths.
    pub body: Body,
    /// Which person becomes the clip.
    pub person: PersonChoice,
    /// Points below this confidence are treated as not seen.
    pub min_confidence: f64,
    /// The longest time without a point that is filled in, seconds. A longer one is reported.
    pub max_gap: f64,
    /// Motion faster than this many hertz is smoothed away.
    pub smooth_hz: f64,
}

impl MocapSettings {
    /// Default settings for a performer.
    #[must_use]
    pub fn new(body: Body) -> Self {
        Self {
            body,
            person: PersonChoice::default(),
            min_confidence: 0.3,
            max_gap: 0.25,
            smooth_hz: 6.0,
        }
    }

    /// Checks the ranges.
    ///
    /// # Errors
    ///
    /// [`MocapError::Setting`] naming the setting and its range.
    pub fn validate(&self) -> Result<(), MocapError> {
        for (name, value, low, high) in [
            ("min_confidence", self.min_confidence, 0.01, 0.99),
            ("max_gap", self.max_gap, 0.0, 2.0),
            ("smooth_hz", self.smooth_hz, 0.5, 30.0),
        ] {
            if !(low..=high).contains(&value) {
                return Err(MocapError::Setting(format!(
                    "{name} is {value}; it must be between {low} and {high}"
                )));
            }
        }
        Ok(())
    }
}

/// How the caller follows and stops the work.
#[derive(Clone, Copy)]
pub struct Watch<'a> {
    /// Asked often; `true` stops the work with [`MocapError::Cancelled`].
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
    /// Told the share done in `0..=1` and what is being done.
    pub progress: &'a dyn Fn(f32, &str),
}

impl Watch<'_> {
    /// Never cancels, reports nothing.
    pub const NONE: Watch<'static> = Watch {
        cancelled: &|| false,
        progress: &|_, _| {},
    };

    pub(crate) fn check(&self) -> Result<(), MocapError> {
        if (self.cancelled)() {
            Err(MocapError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// One uninterrupted stretch of the performer's motion as a clip.
#[derive(Clone, Debug, PartialEq)]
pub struct MocapClip {
    /// Where the clip starts in the video, seconds.
    pub start: f64,
    /// The clip on [`MocapResult::skeleton`], with a `contact.<foot>` curve per foot.
    pub clip: AnimationClip,
}

/// What an import saw and did.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct MocapReport {
    /// Frames the source gave.
    pub frames: usize,
    /// Frames in which the chosen person could be posed.
    pub frames_used: usize,
    /// Different people the source showed.
    pub people: usize,
    /// The chosen person, an index into the people by size.
    pub person: usize,
    /// Mean confidence of the chosen person's points.
    pub confidence: f64,
    /// Root mean square distance between the posed and the seen shoulders and hips, pixels.
    pub reprojection_px: f64,
    /// Gaps that were filled in.
    pub gaps_filled: Vec<Gap>,
    /// Gaps too long to fill: the clip is cut there, or the limb holds its pose.
    pub gaps_long: Vec<Gap>,
    /// How many steps (times a foot is planted) the clips hold.
    pub contacts: usize,
    /// Clips made.
    pub clips: usize,
}

/// The clips of one person.
#[derive(Clone, Debug, PartialEq)]
pub struct MocapResult {
    /// The skeleton the clips play on: the performer's bone lengths, a T-pose facing −z.
    pub skeleton: Skeleton,
    /// The clips in time order; at least one.
    pub clips: Vec<MocapClip>,
    /// What happened.
    pub report: MocapReport,
    /// The chosen person's lifted poses, for a preview.
    pub lifted: LiftedTrack,
    /// Per source frame, which of its people is the chosen person, for a preview.
    pub seen: Vec<Option<usize>>,
}

/// Runs every stage on a source.
///
/// # Errors
///
/// The first stage that fails: see [`MocapError`].
pub fn keypoints_to_clips(
    source: &mut dyn PoseSource,
    lifter: &Lifter,
    settings: &MocapSettings,
    watch: Watch<'_>,
) -> Result<MocapResult, MocapError> {
    settings.validate()?;
    let info = source.info();
    let frames = source::read_all(source, watch.cancelled, &|done, all| {
        let share = all.map_or(0.0, |all| done as f32 / all.max(1) as f32);
        (watch.progress)(share.min(1.0) * 0.5, "reading keypoints");
    })?;
    frames_to_clips(&frames, info, lifter, settings, watch)
}

/// [`keypoints_to_clips`] for frames that were read before.
///
/// # Errors
///
/// As [`keypoints_to_clips`].
pub fn frames_to_clips(
    frames: &[source::PoseFrame],
    info: SourceInfo,
    lifter: &Lifter,
    settings: &MocapSettings,
    watch: Watch<'_>,
) -> Result<MocapResult, MocapError> {
    settings.validate()?;
    info.validate()?;
    if frames.is_empty() {
        return Err(MocapError::Empty("the source has no frames".into()));
    }
    (watch.progress)(0.5, "following people");
    let people = track::follow_people(frames, settings.min_confidence);
    let person = track::choose_person(frames, &people, settings.person, settings.min_confidence)?;
    watch.check()?;
    let lifted = lift::lift_track(frames, &people[person], info.camera(), lifter, settings, watch)?;
    watch.check()?;
    (watch.progress)(0.9, "smoothing");
    let refined = refine::refine(&lifted, settings)?;
    watch.check()?;
    (watch.progress)(0.95, "baking");
    let skeleton = lifted.body.skeleton()?;
    let clips: Vec<MocapClip> = refined
        .sections
        .iter()
        .map(|s| MocapClip {
            start: s.start,
            clip: bake::bake(&lifted.body, s),
        })
        .collect();
    let seen = people[person]
        .at
        .iter()
        .zip(frames)
        .filter_map(|(at, f)| at.and_then(|i| f.people.get(i)));
    let confidence =
        seen.map(source::PersonKeypoints::mean_confidence).sum::<f64>() / people[person].seen.max(1) as f64;
    let report = MocapReport {
        frames: frames.len(),
        frames_used: lifted.frames.iter().filter(|f| f.torso.is_some()).count(),
        people: people.len(),
        person,
        confidence,
        reprojection_px: lifted.error_px,
        gaps_filled: refined.filled,
        gaps_long: refined.long,
        contacts: refined.sections.iter().map(refine::Section::steps).sum(),
        clips: clips.len(),
    };
    Ok(MocapResult {
        skeleton,
        clips,
        report,
        lifted,
        seen: people[person].at.clone(),
    })
}
