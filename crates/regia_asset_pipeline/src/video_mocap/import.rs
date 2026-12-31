// SPDX-License-Identifier: MPL-2.0
//! The whole import: read the points, run every stage, move the motion to a character, write clips.
//!
//! The clips are written to a staging folder inside the output folder and moved into place at the
//! end, so a cancelled or failed import leaves the output folder as it was.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_animation::compress::CompressionSettings;
use regia_animation::retarget::{RetargetOptions, RetargetProfile, Retargeter};
use regia_animation::{AnimationClip, RetargetSolver, Skeleton, SolverComparison};
use regia_asset::{AssetId, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file};

use super::keypoints_json::MAX_KEYPOINT_BYTES;
use super::lift_net::LiftNet;
use super::source::{PoseFrame, read_all};
use super::weights::{NetworkKind, WeightsManifest};
use super::{
    KeypointFile, Lifter, MocapError, MocapReport, MocapResult, MocapSettings, PoseSource, SourceInfo, Watch,
    frames_to_clips,
};

/// Changes when the same input gives different clips.
pub const IMPORTER_VERSION: u32 = 1;

/// Where the 2D points come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PointInput {
    /// The text of a keypoint file.
    Text(String),
    /// A keypoint file.
    File(PathBuf),
    /// A video, with a detector the user supplies (feature `mocap_detector`).
    Video {
        /// The video file.
        video: PathBuf,
        /// The detector's name in the weights manifest and its weight file.
        network: WeightFile,
    },
}

/// A network the user supplies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WeightFile {
    /// Its name in the weights manifest.
    pub name: String,
    /// The weight file.
    pub path: PathBuf,
}

/// Everything an import needs.
#[derive(Clone, Debug)]
pub struct MocapImport {
    /// The points.
    pub input: PointInput,
    /// The network lifter to use instead of the geometric one.
    pub lifter: Option<WeightFile>,
    /// The networks that may be loaded.
    pub manifest: WeightsManifest,
    /// The performer and the stages' settings.
    pub settings: MocapSettings,
    /// The character that receives the motion.
    pub target: Skeleton,
    /// How the motion is moved to the character.
    pub solver: RetargetSolver,
    /// Whether planted feet are held on the character.
    pub foot_plant: bool,
    /// The clips' name; more than one clip gets `-2`, `-3` and so on.
    pub name: String,
}

/// One clip on the character.
#[derive(Clone, Debug)]
pub struct CharacterClip {
    /// Where it starts in the source, seconds.
    pub start: f64,
    /// The clip on the character.
    pub clip: AnimationClip,
    /// Foot slide, joint limits and hand reach of both solvers on this clip.
    pub quality: SolverComparison,
}

/// What [`build`] made, before anything is written.
#[derive(Clone, Debug)]
pub struct MocapBuild {
    /// The picture the points are measured in.
    pub info: SourceInfo,
    /// The points of every frame as the source gave them.
    pub points: Vec<PoseFrame>,
    /// The performer's own motion.
    pub captured: MocapResult,
    /// The motion on the character.
    pub clips: Vec<CharacterClip>,
}

impl MocapBuild {
    /// What the source showed and the stages did.
    #[must_use]
    pub fn report(&self) -> &MocapReport {
        &self.captured.report
    }
}

/// Runs every stage and the retarget, writing nothing.
///
/// # Errors
///
/// The first stage that fails: see [`MocapError`].
pub fn build(import: &MocapImport, watch: Watch<'_>) -> Result<MocapBuild, MocapError> {
    let _span = tracing::info_span!("mocap_import").entered();
    let lifter = match &import.lifter {
        None => Lifter::Geometric,
        Some(file) => {
            let bytes = import
                .manifest
                .load(&file.name, NetworkKind::Lifter, &file.path)?;
            Lifter::Network(Box::new(LiftNet::from_bytes(&bytes)?))
        }
    };
    import.settings.validate()?;
    let mut source = open(&import.input, &import.manifest)?;
    let info = source.info();
    let points = read_all(source.as_mut(), watch.cancelled, &|done, all| {
        let share = all.map_or(0.0, |all| done as f32 / all.max(1) as f32);
        (watch.progress)(share.min(1.0) * 0.5, "reading keypoints");
    })?;
    let captured = frames_to_clips(&points, info, &lifter, &import.settings, watch)?;
    let options = RetargetOptions {
        solver: import.solver,
        foot_plant: import.foot_plant,
        ..RetargetOptions::default()
    };
    let retarget = |e: regia_animation::retarget::RetargetError| MocapError::Retarget(e.to_string());
    let retargeter = Retargeter::with_options(
        &captured.skeleton,
        &RetargetProfile::guess_humanoid(&captured.skeleton),
        &import.target,
        &RetargetProfile::guess_humanoid(&import.target),
        &options,
    )
    .map_err(retarget)?;
    let mut clips = Vec::with_capacity(captured.clips.len());
    for (i, piece) in captured.clips.iter().enumerate() {
        watch.check()?;
        (watch.progress)(0.95, "moving the motion to the character");
        let mut clip = retargeter.retarget_clip(&piece.clip);
        clip.name = if i == 0 {
            import.name.clone()
        } else {
            format!("{}-{}", import.name, i + 1)
        };
        crate::motiondb_cook::scan_clip_finite(&clip).map_err(|e| MocapError::Retarget(e.to_string()))?;
        clips.push(CharacterClip {
            start: piece.start,
            quality: retargeter.compare_solvers(&piece.clip),
            clip,
        });
    }
    Ok(MocapBuild {
        info,
        points,
        captured,
        clips,
    })
}

fn open(input: &PointInput, manifest: &WeightsManifest) -> Result<Box<dyn PoseSource>, MocapError> {
    match input {
        PointInput::Text(text) => Ok(Box::new(KeypointFile::parse(text)?)),
        PointInput::File(path) => {
            let io = |e: std::io::Error| MocapError::Io(format!("cannot read {}: {e}", path.display()));
            let size = std::fs::metadata(path).map_err(io)?.len();
            if size > MAX_KEYPOINT_BYTES {
                return Err(MocapError::Limit(format!(
                    "the keypoint file has {size} bytes, more than {MAX_KEYPOINT_BYTES}"
                )));
            }
            Ok(Box::new(KeypointFile::parse(
                &std::fs::read_to_string(path).map_err(io)?,
            )?))
        }
        #[cfg(feature = "mocap_detector")]
        PointInput::Video { video, network } => {
            let bytes = manifest.load(&network.name, NetworkKind::Detector, &network.path)?;
            Ok(Box::new(super::detector::VideoPoses::open(video, &bytes)?))
        }
        #[cfg(not(feature = "mocap_detector"))]
        PointInput::Video { .. } => {
            let _ = manifest;
            Err(MocapError::Detector(
                "this build has no keypoint detector (feature mocap_detector); import a keypoint file instead".into(),
            ))
        }
    }
}

/// A folder inside the output folder that is removed when dropped.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static STAGING: AtomicU64 = AtomicU64::new(0);

/// Writes the clips of `build` into `folder`, all or none, and returns their paths. A clip of the
/// same name that is already there is replaced.
///
/// # Errors
///
/// [`MocapError::Cancelled`], or [`MocapError::Io`] when a file cannot be encoded, written or moved.
/// The folder is then as it was.
pub fn write(
    import: &MocapImport,
    build: &MocapBuild,
    folder: &Path,
    watch: Watch<'_>,
) -> Result<Vec<PathBuf>, MocapError> {
    let made = !folder.exists();
    let result = write_staged(import, build, folder, watch);
    if made && result.is_err() {
        // Only an empty folder goes; anything another program put there stays.
        let _ = std::fs::remove_dir(folder);
    }
    result
}

fn write_staged(
    import: &MocapImport,
    build: &MocapBuild,
    folder: &Path,
    watch: Watch<'_>,
) -> Result<Vec<PathBuf>, MocapError> {
    let io = |what: &str, path: &Path, e: std::io::Error| {
        MocapError::Io(format!("cannot {what} {}: {e}", path.display()))
    };
    let staging = Staging(folder.join(format!(
        ".mocap-staging-{}-{}",
        std::process::id(),
        STAGING.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir_all(&staging.0).map_err(|e| io("create", &staging.0, e))?;
    let mut staged = Vec::with_capacity(build.clips.len());
    for clip in &build.clips {
        watch.check()?;
        let file = file_name(&clip.clip.name);
        let temp = staging.0.join(&file);
        std::fs::write(&temp, encode(&clip.clip, &import.target)?).map_err(|e| io("write", &temp, e))?;
        staged.push((temp, folder.join(file)));
    }
    watch.check()?;
    // Clips that are replaced wait in the staging folder until every new one is in place.
    let mut moved: Vec<(&PathBuf, Option<PathBuf>)> = Vec::with_capacity(staged.len());
    for (i, (temp, dest)) in staged.iter().enumerate() {
        let old = staging.0.join(format!("replaced-{i}"));
        let kept = dest.exists().then_some(old);
        let step = kept
            .as_ref()
            .map_or(Ok(()), |old| std::fs::rename(dest, old))
            .and_then(|()| std::fs::rename(temp, dest));
        moved.push((dest, kept));
        if let Err(e) = step {
            for (dest, kept) in moved.iter().rev() {
                match kept {
                    Some(old) if old.exists() => {
                        let _ = std::fs::rename(old, dest);
                    }
                    Some(_) => {}
                    None => {
                        let _ = std::fs::remove_file(dest);
                    }
                }
            }
            return Err(io("move into place", dest, e));
        }
    }
    (watch.progress)(1.0, "done");
    Ok(staged.into_iter().map(|(_, dest)| dest).collect())
}

/// [`build`], then [`write()`].
///
/// # Errors
///
/// As both.
pub fn run(
    import: &MocapImport,
    folder: &Path,
    watch: Watch<'_>,
) -> Result<(MocapBuild, Vec<PathBuf>), MocapError> {
    let built = build(import, watch)?;
    let files = write(import, &built, folder, watch)?;
    Ok((built, files))
}

/// The file name of a clip: letters, digits, `-`, `_` and `.` kept, others `_`.
fn file_name(clip: &str) -> String {
    let kept = |c: char| {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            c
        } else {
            '_'
        }
    };
    let name: String = clip.chars().map(kept).collect();
    if name.trim_matches('.').is_empty() {
        "capture.cooked".into()
    } else {
        format!("{name}.cooked")
    }
}

/// The bytes of a cooked clip, the same payload every imported clip has.
fn encode(clip: &AnimationClip, target: &Skeleton) -> Result<Vec<u8>, MocapError> {
    let bad = |e: String| MocapError::Io(format!("cannot encode {:?}: {e}", clip.name));
    let payload = clip
        .to_compressed_cooked_payload(Some(target), &CompressionSettings::default())
        .map_err(|e| bad(e.to_string()))?;
    let parent = AssetId::sub_asset(AssetId::NIL, "video-mocap");
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of("regia_animation::AnimationClip"),
        asset_id: AssetId::sub_asset(parent, &clip.name),
        importer_version: IMPORTER_VERSION,
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    encode_cooked_file(&header, &payload).map_err(|e| bad(e.to_string()))
}
