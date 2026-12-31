// SPDX-License-Identifier: MPL-2.0
//! The keypoint file: 2D body points from any detector, as JSON (`docs/formats/mocap-keypoints.md`).
//!
//! ```json
//! { "format": "regia-keypoints", "version": 1, "layout": "coco17",
//!   "image_size": [1280, 720], "camera": { "focal_px": 1100.0 },
//!   "frames": [ { "time": 0.0, "people": [ { "id": 1, "keypoints": [[640, 80, 0.9], …] } ] } ] }
//! ```

use serde::{Deserialize, Serialize};

use super::MocapError;
use super::source::{
    KEYPOINTS, Keypoint2, MAX_FRAMES, MAX_PEOPLE, PersonKeypoints, PoseFrame, PoseSource, SourceInfo,
    check_frame,
};

/// The `format` field of a keypoint file.
pub const KEYPOINT_FORMAT: &str = "regia-keypoints";
/// The version this engine writes and reads.
pub const KEYPOINT_VERSION: u32 = 1;
/// The largest keypoint file read, bytes.
pub const MAX_KEYPOINT_BYTES: u64 = 256 * 1024 * 1024;

const LAYOUT: &str = "coco17";

#[derive(Debug, Serialize, Deserialize)]
struct FileDoc {
    format: String,
    version: u32,
    layout: String,
    image_size: [f64; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    camera: Option<CameraDoc>,
    frames: Vec<FrameDoc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CameraDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_px: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FrameDoc {
    time: f64,
    people: Vec<PersonDoc>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersonDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<u32>,
    keypoints: PointsDoc,
}

/// `[[x, y, confidence], …]`, or the same numbers in one flat list.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum PointsDoc {
    Rows(Vec<[f64; 3]>),
    Flat(Vec<f64>),
}

/// The fields read before the rest, so a newer file is refused by its version and not by the first
/// field that changed.
#[derive(Deserialize)]
struct HeadDoc {
    format: Option<String>,
    version: Option<u32>,
}

/// The file's shape, for `cargo xtask check-formats`.
#[must_use]
pub fn keypoint_schema_fingerprint() -> String {
    format!(
        "{{format: {KEYPOINT_FORMAT:?}, version: u32, layout: {LAYOUT:?}, image_size: [f64; 2], camera?: {{focal_px?: f64}}, \
         frames: [{{time: f64, people: [{{id?: u32, keypoints: [[f64; 3]; {KEYPOINTS}] | [f64; {}]}}]}}]}}",
        KEYPOINTS * 3
    )
}

/// Older keypoint-file versions that still load: none.
#[must_use]
pub fn keypoint_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The version a keypoint file states; `None` for JSON that is not a keypoint file.
///
/// # Errors
///
/// [`MocapError::Json`] for text that is not a JSON object.
pub fn keypoint_file_version(text: &str) -> Result<Option<u32>, MocapError> {
    let head: HeadDoc = serde_json::from_str(text).map_err(|e| MocapError::Json(e.to_string()))?;
    Ok((head.format.as_deref() == Some(KEYPOINT_FORMAT)).then(|| head.version.unwrap_or(0)))
}

/// A keypoint file in memory; as a [`PoseSource`] it hands out its frames in order.
#[derive(Clone, Debug, PartialEq)]
pub struct KeypointFile {
    /// Image size and focal length.
    pub info: SourceInfo,
    /// The frames, times strictly increasing.
    pub frames: Vec<PoseFrame>,
    next: usize,
}

impl KeypointFile {
    /// A file of `frames`.
    ///
    /// # Errors
    ///
    /// As [`Self::parse`] for the values.
    pub fn new(image_size: [f64; 2], focal: Option<f64>, frames: Vec<PoseFrame>) -> Result<Self, MocapError> {
        let info = SourceInfo {
            image_size,
            focal,
            frames: Some(frames.len()),
        };
        info.validate()?;
        if frames.is_empty() {
            return Err(MocapError::Empty("the file has no frames".into()));
        }
        let mut before = None;
        for (i, frame) in frames.iter().enumerate() {
            check_frame(i, before, frame)?;
            before = Some(frame.time);
        }
        Ok(Self {
            info,
            frames,
            next: 0,
        })
    }

    /// Parses a keypoint file.
    ///
    /// # Errors
    ///
    /// [`MocapError::Json`] for text that is not such a file, [`MocapError::Version`] for another
    /// version, [`MocapError::Layout`] for another point layout, [`MocapError::Count`] for a person
    /// without exactly 17 points, and the frame errors of [`super::source::read_all`].
    pub fn parse(text: &str) -> Result<Self, MocapError> {
        let _span = tracing::info_span!("keypoints_parse", bytes = text.len()).entered();
        if text.len() as u64 > MAX_KEYPOINT_BYTES {
            return Err(MocapError::Limit(format!(
                "the file is {} bytes, more than {MAX_KEYPOINT_BYTES}",
                text.len()
            )));
        }
        let json = |e: serde_json::Error| MocapError::Json(e.to_string());
        let head: HeadDoc = serde_json::from_str(text).map_err(json)?;
        if head.format.as_deref() != Some(KEYPOINT_FORMAT) {
            return Err(MocapError::Json(format!(
                "\"format\" must be {KEYPOINT_FORMAT:?}, found {:?}",
                head.format.unwrap_or_default()
            )));
        }
        match head.version {
            Some(KEYPOINT_VERSION) => {}
            other => {
                return Err(MocapError::Version {
                    found: other.unwrap_or(0),
                    supported: KEYPOINT_VERSION,
                });
            }
        }
        let doc: FileDoc = serde_json::from_str(text).map_err(json)?;
        if doc.layout != LAYOUT {
            return Err(MocapError::Layout(doc.layout));
        }
        if doc.frames.len() > MAX_FRAMES {
            return Err(MocapError::Limit(format!(
                "{} frames, more than {MAX_FRAMES}",
                doc.frames.len()
            )));
        }
        let mut frames = Vec::with_capacity(doc.frames.len());
        for (i, frame) in doc.frames.into_iter().enumerate() {
            if frame.people.len() > MAX_PEOPLE {
                return Err(MocapError::Limit(format!(
                    "frame {i} lists {} people, more than {MAX_PEOPLE}",
                    frame.people.len()
                )));
            }
            let mut people = Vec::with_capacity(frame.people.len());
            for (who, person) in frame.people.into_iter().enumerate() {
                people.push(PersonKeypoints {
                    id: person.id,
                    points: points(person.keypoints, i, who)?,
                });
            }
            people_ids_differ(i, &people)?;
            frames.push(PoseFrame {
                time: frame.time,
                people,
            });
        }
        Self::new(doc.image_size, doc.camera.and_then(|c| c.focal_px), frames)
    }

    /// The file's text.
    ///
    /// # Errors
    ///
    /// [`MocapError::Json`] when the text cannot be built.
    pub fn to_json(&self) -> Result<String, MocapError> {
        let doc = FileDoc {
            format: KEYPOINT_FORMAT.into(),
            version: KEYPOINT_VERSION,
            layout: LAYOUT.into(),
            image_size: self.info.image_size,
            camera: self.info.focal.map(|f| CameraDoc { focal_px: Some(f) }),
            frames: self
                .frames
                .iter()
                .map(|f| FrameDoc {
                    time: f.time,
                    people: f
                        .people
                        .iter()
                        .map(|p| PersonDoc {
                            id: p.id,
                            keypoints: PointsDoc::Rows(
                                p.points.iter().map(|k| [k.x, k.y, k.confidence]).collect(),
                            ),
                        })
                        .collect(),
                })
                .collect(),
        };
        serde_json::to_string(&doc).map_err(|e| MocapError::Json(e.to_string()))
    }
}

fn points(doc: PointsDoc, frame: usize, who: usize) -> Result<[Keypoint2; KEYPOINTS], MocapError> {
    let count = |found: String| MocapError::Count(format!("frame {frame}, person {who}: {found}"));
    let rows = match doc {
        PointsDoc::Rows(rows) => rows,
        PointsDoc::Flat(flat) => {
            let (rows, rest) = flat.as_chunks::<3>();
            if !rest.is_empty() {
                return Err(count(format!(
                    "{} numbers, expected {}",
                    flat.len(),
                    KEYPOINTS * 3
                )));
            }
            rows.to_vec()
        }
    };
    if rows.len() != KEYPOINTS {
        return Err(count(format!("{} points, expected {KEYPOINTS}", rows.len())));
    }
    let mut out = [Keypoint2::default(); KEYPOINTS];
    for (slot, [x, y, confidence]) in out.iter_mut().zip(rows) {
        *slot = Keypoint2 { x, y, confidence };
    }
    Ok(out)
}

fn people_ids_differ(frame: usize, people: &[PersonKeypoints]) -> Result<(), MocapError> {
    let mut ids: Vec<u32> = people.iter().filter_map(|p| p.id).collect();
    ids.sort_unstable();
    match ids.windows(2).find(|w| w[0] == w[1]) {
        Some(w) => Err(MocapError::Count(format!(
            "frame {frame} lists person {} twice",
            w[0]
        ))),
        None => Ok(()),
    }
}

impl PoseSource for KeypointFile {
    fn info(&self) -> SourceInfo {
        self.info
    }

    fn next_frame(&mut self) -> Result<Option<PoseFrame>, MocapError> {
        let frame = self.frames.get(self.next).cloned();
        self.next += usize::from(frame.is_some());
        Ok(frame)
    }
}
