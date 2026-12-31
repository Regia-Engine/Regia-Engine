// SPDX-License-Identifier: MPL-2.0
//! The input side: 2D body keypoints over time, whoever found them.
//!
//! A [`PoseSource`] hands out one [`PoseFrame`] at a time: the frame's time and, for each person in
//! it, 17 keypoints in pixels with a confidence. Everything after this point works the same for
//! an imported file and for a detector.

use regia_core::glam::DVec3;

use super::MocapError;

/// Number of keypoints of a person ([`Joint2`]).
pub const KEYPOINTS: usize = 17;
/// The most people a frame may list.
pub const MAX_PEOPLE: usize = 64;
/// The most frames one import reads (about one hour at 30 frames per second).
pub const MAX_FRAMES: usize = 108_000;
/// The largest image side a source may state, pixels.
pub const MAX_IMAGE_SIDE: f64 = 32_768.0;

/// The body points of a frame, in the order of the public COCO person keypoints. Left and right
/// are the performer's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Joint2 {
    /// Nose.
    Nose = 0,
    /// Left eye.
    LeftEye,
    /// Right eye.
    RightEye,
    /// Left ear.
    LeftEar,
    /// Right ear.
    RightEar,
    /// Left shoulder.
    LeftShoulder,
    /// Right shoulder.
    RightShoulder,
    /// Left elbow.
    LeftElbow,
    /// Right elbow.
    RightElbow,
    /// Left wrist.
    LeftWrist,
    /// Right wrist.
    RightWrist,
    /// Left hip.
    LeftHip,
    /// Right hip.
    RightHip,
    /// Left knee.
    LeftKnee,
    /// Right knee.
    RightKnee,
    /// Left ankle.
    LeftAnkle,
    /// Right ankle.
    RightAnkle,
}

/// The names of [`Joint2`], in order, as reports print them.
pub const JOINT_NAMES: [&str; KEYPOINTS] = [
    "nose",
    "left_eye",
    "right_eye",
    "left_ear",
    "right_ear",
    "left_shoulder",
    "right_shoulder",
    "left_elbow",
    "right_elbow",
    "left_wrist",
    "right_wrist",
    "left_hip",
    "right_hip",
    "left_knee",
    "right_knee",
    "left_ankle",
    "right_ankle",
];

/// The lines a drawn skeleton connects, as pairs of [`Joint2`] indices.
pub const LINKS: [(usize, usize); 16] = [
    (0, 1),
    (0, 2),
    (1, 3),
    (2, 4),
    (5, 6),
    (5, 7),
    (7, 9),
    (6, 8),
    (8, 10),
    (5, 11),
    (6, 12),
    (11, 12),
    (11, 13),
    (13, 15),
    (12, 14),
    (14, 16),
];

/// One found body point: pixels from the image's top left corner (y down) and a confidence in
/// `0..=1`, 0 for a point that was not found.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Keypoint2 {
    /// Pixels from the left edge.
    pub x: f64,
    /// Pixels from the top edge.
    pub y: f64,
    /// How sure the source is, `0..=1`.
    pub confidence: f64,
}

/// One person of a frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PersonKeypoints {
    /// The source's own person id, when it follows people itself.
    pub id: Option<u32>,
    /// The points, indexed by [`Joint2`].
    pub points: [Keypoint2; KEYPOINTS],
}

impl PersonKeypoints {
    /// The box around the points at or above `min_confidence`, as `[left, top, right, bottom]`.
    #[must_use]
    pub fn bounds(&self, min_confidence: f64) -> Option<[f64; 4]> {
        let mut found: Option<[f64; 4]> = None;
        for p in self.points.iter().filter(|p| p.confidence >= min_confidence) {
            let b = found.get_or_insert([p.x, p.y, p.x, p.y]);
            *b = [b[0].min(p.x), b[1].min(p.y), b[2].max(p.x), b[3].max(p.y)];
        }
        found
    }

    /// The mean confidence over all points.
    #[must_use]
    pub fn mean_confidence(&self) -> f64 {
        self.points.iter().map(|p| p.confidence).sum::<f64>() / KEYPOINTS as f64
    }
}

/// Everyone found at one time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PoseFrame {
    /// Seconds from the start of the video.
    pub time: f64,
    /// The people of the frame, in any order.
    pub people: Vec<PersonKeypoints>,
}

/// What a source knows before its first frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceInfo {
    /// Image width and height in pixels.
    pub image_size: [f64; 2],
    /// Focal length in pixels, when known.
    pub focal: Option<f64>,
    /// How many frames to expect, for progress only.
    pub frames: Option<usize>,
}

impl SourceInfo {
    /// The camera of the source: the stated focal length, or a field of view of 60 degrees across
    /// the longer side, close to the main camera of most phones.
    #[must_use]
    pub fn camera(&self) -> Camera {
        let [w, h] = self.image_size;
        Camera {
            focal: self
                .focal
                .unwrap_or(0.5 * w.max(h) / (0.5 * DEFAULT_FOV_DEGREES).to_radians().tan()),
            center: [w * 0.5, h * 0.5],
        }
    }

    /// Checks the stated sizes.
    ///
    /// # Errors
    ///
    /// [`MocapError::Camera`] for a size or focal length that is not a usable number.
    pub fn validate(&self) -> Result<(), MocapError> {
        for side in self.image_size {
            if !(side.is_finite() && (1.0..=MAX_IMAGE_SIDE).contains(&side)) {
                return Err(MocapError::Camera(format!(
                    "image size {side} must be between 1 and {MAX_IMAGE_SIDE} pixels"
                )));
            }
        }
        if let Some(focal) = self.focal {
            let long = self.image_size[0].max(self.image_size[1]);
            if !(focal.is_finite() && focal >= 0.1 * long && focal <= 100.0 * long) {
                return Err(MocapError::Camera(format!(
                    "focal length {focal} must be between 0.1 and 100 times the longer image side"
                )));
            }
        }
        Ok(())
    }
}

/// The field of view across the longer image side when a source states no focal length, degrees.
pub const DEFAULT_FOV_DEGREES: f64 = 60.0;

/// A pinhole camera without lens distortion. Camera space has x right, y up and looks along −z.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// Focal length in pixels.
    pub focal: f64,
    /// The principal point in pixels.
    pub center: [f64; 2],
}

impl Camera {
    /// The unit direction from the camera through a pixel.
    #[must_use]
    pub fn ray(&self, x: f64, y: f64) -> DVec3 {
        DVec3::new(
            (x - self.center[0]) / self.focal,
            (self.center[1] - y) / self.focal,
            -1.0,
        )
        .normalize()
    }

    /// The pixel a camera-space point lands on. A point closer than 5 cm, or behind the camera, is
    /// treated as 5 cm away so a fit can move it back into view.
    #[must_use]
    pub fn project(&self, p: DVec3) -> [f64; 2] {
        let depth = (-p.z).max(0.05);
        [
            self.center[0] + self.focal * p.x / depth,
            self.center[1] - self.focal * p.y / depth,
        ]
    }
}

/// A supplier of keypoint frames in time order.
pub trait PoseSource {
    /// Image size, focal length and frame count.
    fn info(&self) -> SourceInfo;

    /// The next frame, or `None` after the last.
    ///
    /// # Errors
    ///
    /// Whatever stops the source: a video that cannot be decoded, a detector that fails.
    fn next_frame(&mut self) -> Result<Option<PoseFrame>, MocapError>;
}

/// Reads a source to its end, with the limits every source obeys.
///
/// # Errors
///
/// The source's own error, [`MocapError::Limit`] over [`MAX_FRAMES`] or [`MAX_PEOPLE`],
/// [`MocapError::Time`] or [`MocapError::NonFinite`] for a bad frame, [`MocapError::Cancelled`].
pub fn read_all(
    source: &mut dyn PoseSource,
    cancelled: &dyn Fn() -> bool,
    progress: &dyn Fn(usize, Option<usize>),
) -> Result<Vec<PoseFrame>, MocapError> {
    let info = source.info();
    info.validate()?;
    let mut frames: Vec<PoseFrame> = Vec::new();
    while let Some(frame) = source.next_frame()? {
        if cancelled() {
            return Err(MocapError::Cancelled);
        }
        check_frame(frames.len(), frames.last().map(|f| f.time), &frame)?;
        frames.push(frame);
        progress(frames.len(), info.frames);
    }
    Ok(frames)
}

/// Checks one frame against the limits and the frame before it.
///
/// # Errors
///
/// As [`read_all`].
pub(crate) fn check_frame(index: usize, before: Option<f64>, frame: &PoseFrame) -> Result<(), MocapError> {
    if index >= MAX_FRAMES {
        return Err(MocapError::Limit(format!("more than {MAX_FRAMES} frames")));
    }
    if frame.people.len() > MAX_PEOPLE {
        return Err(MocapError::Limit(format!(
            "frame {index} lists {} people, more than {MAX_PEOPLE}",
            frame.people.len()
        )));
    }
    if !(frame.time.is_finite() && (0.0..=MAX_TIME).contains(&frame.time)) {
        return Err(MocapError::Time(format!(
            "frame {index} is at {} s; times must be between 0 and {MAX_TIME}",
            frame.time
        )));
    }
    if let Some(before) = before
        && frame.time - before < MIN_STEP
    {
        return Err(MocapError::Time(format!(
            "frame {index} at {} s does not come after the frame before it at {before} s",
            frame.time
        )));
    }
    for (who, person) in frame.people.iter().enumerate() {
        for (k, p) in person.points.iter().enumerate() {
            let place = || format!("frame {index}, person {who}, {}", JOINT_NAMES[k]);
            if !(p.x.is_finite() && p.y.is_finite() && p.confidence.is_finite()) {
                return Err(MocapError::NonFinite(place()));
            }
            if p.x.abs() > 4.0 * MAX_IMAGE_SIDE || p.y.abs() > 4.0 * MAX_IMAGE_SIDE {
                return Err(MocapError::Keypoint(format!(
                    "{}: ({}, {}) is far outside the image",
                    place(),
                    p.x,
                    p.y
                )));
            }
            if !(0.0..=1.0).contains(&p.confidence) {
                return Err(MocapError::Keypoint(format!(
                    "{}: confidence {} is not between 0 and 1",
                    place(),
                    p.confidence
                )));
            }
        }
    }
    Ok(())
}

/// The latest time a frame may have, seconds.
const MAX_TIME: f64 = 86_400.0;
/// The shortest step between two frames, seconds (a 1000 frames per second camera).
const MIN_STEP: f64 = 0.000_9;
