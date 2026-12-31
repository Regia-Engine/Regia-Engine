// SPDX-License-Identifier: MPL-2.0
//! Keypoints from a video: a 2D keypoint network the user supplies, run on each picture.
//!
//! The network is an ONNX file with one picture as input (`1 x height x width x 3`, red, green, blue,
//! values `0..=255` as float, int32 or uint8) and one `1 x 1 x 17 x 3` output: for each body point
//! its row, its column (both as a fraction of the input square) and a score. That is the published
//! interface of the single-pose networks in `weights.ron`. The network finds one person; use a
//! keypoint file for a scene with several.
//!
//! Inference is `tract` (pure Rust), on the CPU, on this machine.

use std::fmt::Display;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use regia_media::codec::DecodedPicture;
use regia_media::session::{AudioChoice, FeedPoll, Session, SessionOptions};
use tract_onnx::prelude::{
    DatumType, Framework, InferenceModelExt, IntoRunnable, IntoTValue, Tensor, TypedRunnableModel, tvec,
};

use super::source::{KEYPOINTS, Keypoint2, MAX_IMAGE_SIDE, PersonKeypoints, PoseFrame, SourceInfo};
use super::{MocapError, PoseSource};

/// The largest input side a network may have, pixels.
pub const MAX_INPUT_SIDE: usize = 1024;

fn failed(what: &str, e: impl Display) -> MocapError {
    // The alternate form prints the whole chain of causes on one line.
    MocapError::Detector(format!("{what}: {e:#}"))
}

/// A loaded keypoint network.
pub struct PoseNetwork {
    plan: Arc<TypedRunnableModel>,
    height: usize,
    width: usize,
    kind: DatumType,
}

impl std::fmt::Debug for PoseNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoseNetwork")
            .field("height", &self.height)
            .field("width", &self.width)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl PoseNetwork {
    /// Reads and prepares an ONNX network.
    ///
    /// # Errors
    ///
    /// [`MocapError::Detector`] when the file is not an ONNX network this build can run, or its input
    /// is not one picture as the module documentation describes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MocapError> {
        let model = tract_onnx::onnx()
            .model_for_read(&mut Cursor::new(bytes))
            .and_then(InferenceModelExt::into_optimized)
            .map_err(|e| failed("cannot read the network", e))?;
        if model.inputs.len() != 1 || model.outputs.is_empty() {
            return Err(MocapError::Detector(format!(
                "the network has {} inputs and {} outputs instead of 1 and 1",
                model.inputs.len(),
                model.outputs.len()
            )));
        }
        let fact = model
            .input_fact(0)
            .map_err(|e| failed("cannot read the network's input", e))?;
        let kind = fact.datum_type;
        let shape = fact.shape.as_concrete().map(<[usize]>::to_vec);
        let Some([1, height, width, 3]) = shape.as_deref() else {
            return Err(MocapError::Detector(format!(
                "the network's input is {:?} instead of 1 x height x width x 3",
                fact.shape
            )));
        };
        let (height, width) = (*height, *width);
        if !(1..=MAX_INPUT_SIDE).contains(&height) || !(1..=MAX_INPUT_SIDE).contains(&width) {
            return Err(MocapError::Detector(format!(
                "the network's input is {width} by {height}, more than {MAX_INPUT_SIDE} pixels a side"
            )));
        }
        if ![DatumType::F32, DatumType::I32, DatumType::U8].contains(&kind) {
            return Err(MocapError::Detector(format!(
                "the network's input has {kind:?} values; float, int32 and uint8 are supported"
            )));
        }
        let plan = model
            .into_runnable()
            .map_err(|e| failed("cannot prepare the network", e))?;
        Ok(Self {
            plan,
            height,
            width,
            kind,
        })
    }

    /// Finds the body points in a picture of tightly packed RGBA bytes. The points are in the
    /// picture's own pixels.
    ///
    /// # Errors
    ///
    /// [`MocapError::Detector`] when the network fails or answers something other than 17 points.
    pub fn find(&self, rgba: &[u8], width: usize, height: usize) -> Result<PersonKeypoints, MocapError> {
        let fit = Letterbox::new([width, height], [self.width, self.height]);
        let input = fit.resample(rgba);
        let shape = [1, self.height, self.width, 3];
        let tensor = match self.kind {
            DatumType::F32 => Tensor::from_shape(&shape, &input),
            DatumType::I32 => {
                let whole: Vec<i32> = input.iter().map(|v| v.round() as i32).collect();
                Tensor::from_shape(&shape, &whole)
            }
            _ => {
                let bytes: Vec<u8> = input.iter().map(|v| v.round() as u8).collect();
                Tensor::from_shape(&shape, &bytes)
            }
        }
        .map_err(|e| failed("cannot fill the network's input", e))?;
        let outputs = self
            .plan
            .run(tvec!(tensor.into_tvalue()))
            .map_err(|e| failed("the network failed", e))?;
        let answer = outputs
            .first()
            .ok_or_else(|| MocapError::Detector("the network gave no output".into()))?;
        let answer = answer
            .cast_to::<f32>()
            .map_err(|e| failed("the network's output is not numeric", e))?;
        let view = answer
            .to_plain_array_view::<f32>()
            .map_err(|e| failed("cannot read the network's output", e))?;
        let values: Vec<f32> = view.iter().copied().collect();
        if values.len() != KEYPOINTS * 3 {
            return Err(MocapError::Detector(format!(
                "the network's output is {:?} instead of 1 x 1 x {KEYPOINTS} x 3",
                view.shape()
            )));
        }
        let mut person = PersonKeypoints::default();
        for (point, value) in person.points.iter_mut().zip(values.as_chunks::<3>().0) {
            if value.iter().any(|v| !v.is_finite()) {
                return Err(MocapError::Detector(
                    "the network's output has a value that is not a finite number".into(),
                ));
            }
            let [row, column, score] = value.map(f64::from);
            let [x, y] = fit.to_picture([column * self.width as f64, row * self.height as f64]);
            // A point on the padding around the picture was not seen.
            let inside = (0.0..=width as f64).contains(&x) && (0.0..=height as f64).contains(&y);
            *point = Keypoint2 {
                x: x.clamp(0.0, width as f64),
                y: y.clamp(0.0, height as f64),
                confidence: if inside { score.clamp(0.0, 1.0) } else { 0.0 },
            };
        }
        Ok(person)
    }
}

/// A picture scaled to fit a network's input, centered, with black bars.
#[derive(Clone, Copy, Debug)]
struct Letterbox {
    from: [usize; 2],
    to: [usize; 2],
    /// Input pixels per picture pixel.
    scale: f64,
    /// Where the picture's left top corner lands.
    offset: [f64; 2],
}

impl Letterbox {
    fn new(from: [usize; 2], to: [usize; 2]) -> Self {
        let size = |v: usize| v.max(1) as f64;
        let scale = (size(to[0]) / size(from[0])).min(size(to[1]) / size(from[1]));
        Self {
            from,
            to,
            scale,
            offset: [0, 1].map(|i| 0.5 * (size(to[i]) - size(from[i]) * scale)),
        }
    }

    fn to_picture(self, p: [f64; 2]) -> [f64; 2] {
        [0, 1].map(|i| (p[i] - self.offset[i]) / self.scale)
    }

    /// The network's input as interleaved red, green and blue in `0..=255`. Each input pixel is the
    /// mean of the picture's pixels under it, so a large picture does not lose thin limbs.
    fn resample(self, rgba: &[u8]) -> Vec<f32> {
        let [width, height] = self.from;
        // The picture pixels under input pixel `i` along one side; empty on the bars.
        let span = |i: usize, axis: usize, side: usize| {
            let at = |edge: f64| (edge - self.offset[axis]) / self.scale;
            let (from, to) = (at(i as f64), at(i as f64 + 1.0));
            if side == 0 || 0.5 * (from + to) < 0.0 || 0.5 * (from + to) >= side as f64 {
                return 0..0;
            }
            let first = (from.round().max(0.0) as usize).min(side - 1);
            let last = (to.round().max(0.0) as usize).clamp(first + 1, side);
            first..last
        };
        let columns: Vec<_> = (0..self.to[0]).map(|x| span(x, 0, width)).collect();
        let mut out = Vec::with_capacity(self.to[0] * self.to[1] * 3);
        for y in 0..self.to[1] {
            let rows = span(y, 1, height);
            for columns in &columns {
                let mut sum = [0u32; 3];
                let mut count = 0u32;
                for row in rows.clone() {
                    let line = rgba.get(row * width * 4..(row + 1) * width * 4).unwrap_or(&[]);
                    for pixel in line.as_chunks::<4>().0.get(columns.clone()).unwrap_or(&[]) {
                        for (sum, value) in sum.iter_mut().zip(pixel) {
                            *sum += u32::from(*value);
                        }
                        count += 1;
                    }
                }
                out.extend(sum.map(|s| s as f32 / count.max(1) as f32));
            }
        }
        out
    }
}

/// The keypoints of a WebM video, one frame per picture.
pub struct VideoPoses {
    session: Session,
    network: PoseNetwork,
    info: SourceInfo,
    first: Option<DecodedPicture>,
    start_ns: i64,
}

impl std::fmt::Debug for VideoPoses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoPoses")
            .field("network", &self.network)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl VideoPoses {
    /// Opens a video and a network. Take the network's bytes from
    /// [`WeightsManifest::load`](super::weights::WeightsManifest::load), which checks their pin.
    ///
    /// # Errors
    ///
    /// [`MocapError::Io`] or [`MocapError::Video`] for the video, [`MocapError::Detector`] for the
    /// network.
    pub fn open(video: &Path, network: &[u8]) -> Result<Self, MocapError> {
        let network = PoseNetwork::from_bytes(network)?;
        let file = std::fs::File::open(video)
            .map_err(|e| MocapError::Io(format!("cannot open {}: {e}", video.display())))?;
        let options = SessionOptions {
            audio: AudioChoice::None,
            ..SessionOptions::default()
        };
        let mut session = Session::open(std::io::BufReader::new(file), &options, None)
            .map_err(|e| MocapError::Video(e.to_string()))?;
        let Some(first) = next_picture(&mut session)? else {
            return Err(MocapError::Video(format!("{} has no picture", video.display())));
        };
        let media = session.info();
        let frame_ns = media.video_track().and_then(|t| t.default_duration_ns);
        let info = SourceInfo {
            image_size: [f64::from(first.width), f64::from(first.height)],
            focal: None,
            frames: media
                .duration_ns
                .zip(frame_ns.filter(|ns| *ns > 0))
                .map(|(all, one)| usize::try_from(all / one).unwrap_or(usize::MAX)),
        };
        if info.image_size.iter().any(|side| *side > MAX_IMAGE_SIDE) {
            return Err(MocapError::Video(format!(
                "a picture of {} by {} is too large",
                first.width, first.height
            )));
        }
        Ok(Self {
            session,
            network,
            info,
            start_ns: first.pts_ns,
            first: Some(first),
        })
    }
}

/// The next picture; `None` at the end.
fn next_picture(session: &mut Session) -> Result<Option<DecodedPicture>, MocapError> {
    match session.next_picture() {
        FeedPoll::Frame(picture) => Ok(Some(picture)),
        FeedPoll::End | FeedPoll::Pending => Ok(None),
        FeedPoll::Failed(e) => Err(MocapError::Video(e.to_string())),
    }
}

impl PoseSource for VideoPoses {
    fn info(&self) -> SourceInfo {
        self.info
    }

    fn next_frame(&mut self) -> Result<Option<PoseFrame>, MocapError> {
        let picture = match self.first.take() {
            Some(first) => first,
            None => match next_picture(&mut self.session)? {
                Some(picture) => picture,
                None => return Ok(None),
            },
        };
        let _span = tracing::info_span!("mocap_detect").entered();
        if [f64::from(picture.width), f64::from(picture.height)] != self.info.image_size {
            return Err(MocapError::Video(
                "the picture size changes inside the video".into(),
            ));
        }
        let rgba = regia_media::reference::picture_to_rgba8(&picture);
        let person = self
            .network
            .find(&rgba, picture.width as usize, picture.height as usize)?;
        Ok(Some(PoseFrame {
            time: (picture.pts_ns - self.start_ns) as f64 * 1e-9,
            people: vec![person],
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
