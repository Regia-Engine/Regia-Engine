// SPDX-License-Identifier: MPL-2.0
//! New clips from the preview (`docs/specs/17-animation.md` § 5.11, ADR-13599): a one-pose clip
//! from the pose the preview shows, or a keyed clip from a stretch of the recorder's frames,
//! written as a cooked clip and opened in the clip viewer.
//!
//! Writing a clip creates an asset file; it changes no open document, so it is not an undo step
//! (the file stays when the graph's edits are undone). The clip joins the preview rig so graphs
//! and blend spaces can use it at once.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::compress::CompressionSettings;
use regia_animation::pose::Pose;
use regia_animation::skeleton::Skeleton;
use regia_asset::{AssetId, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

use super::recorder::RecordedFrame;
use super::retarget_panel::{BATCH_IMPORTER_VERSION, clip_file_name};
use super::{AnimEditor, PreviewRig};
use crate::data_panels::PanelError;

/// The frame rate a recording is keyed at when none is given (the play world's fixed step).
pub const DEFAULT_FPS: f32 = 60.0;
/// The longest clip name accepted, bytes.
pub const MAX_NAME_BYTES: usize = 64;
/// Where new clips go under the project root when no path is given.
pub const CLIP_DIR: &str = "assets/clips";

/// What a new clip is made from.
#[derive(Clone, Debug, PartialEq)]
pub enum NewClipSource {
    /// The pose the preview shows now.
    Pose,
    /// Recorder frames `first..=last` (positions in the recording, 0 = the oldest kept), keyed at
    /// `fps` frames per second of play.
    Recording {
        /// The first frame.
        first: usize,
        /// The last frame (inclusive).
        last: usize,
        /// Play frames per second.
        fps: f32,
    },
}

/// A request for [`create_clip`].
#[derive(Clone, Debug, PartialEq)]
pub struct NewClipRequest {
    /// The clip's name.
    pub name: String,
    /// What it is made from.
    pub source: NewClipSource,
    /// The file to write (`.cooked`); `None` = `<project>/assets/clips/<name>.cooked`.
    pub path: Option<PathBuf>,
    /// Replace an existing file and a rig clip of the same name.
    pub overwrite: bool,
}

/// A clip written by [`create_clip`].
#[derive(Clone, Debug, PartialEq)]
pub struct NewClip {
    /// Its name.
    pub clip: String,
    /// The file written.
    pub path: PathBuf,
    /// Poses keyed.
    pub frames: usize,
    /// Duration, seconds.
    pub duration: f32,
    /// Joints animated.
    pub joints: usize,
}

/// A clip that holds `pose` (one key per joint), one 30 Hz frame long so playback and looping
/// have a non-zero duration.
#[must_use]
pub fn clip_from_pose(name: &str, pose: &Pose) -> AnimationClip {
    let mut clip = AnimationClip::empty(name, 1.0 / 30.0);
    clip.tracks = (0..pose.len())
        .map(|j| JointTrack {
            joint: j as u32,
            translations: TrackCurve::Static(pose.translations[j]),
            rotations: TrackCurve::Static(pose.rotations[j]),
            scales: TrackCurve::Static(pose.scales[j]),
        })
        .collect();
    clip
}

/// A static curve when every value equals the first, else timed keys.
fn curve<T: Copy + PartialEq>(times: &[f32], values: Vec<T>) -> TrackCurve<T> {
    match values.first() {
        Some(first) if values.iter().all(|v| v == first) => TrackCurve::Static(*first),
        _ => TrackCurve::Animated {
            times: times.to_vec(),
            values,
            exact_rotation: false,
        },
    }
}

/// A clip keyed with `poses` at `times` (strictly increasing, starting at 0). Joints that do
/// not move collapse to static tracks. Rotations are kept on one hemisphere from key to key so
/// interpolation takes the short way. One pose gives [`clip_from_pose`].
#[must_use]
pub fn clip_from_frames(name: &str, times: &[f32], poses: &[&Pose]) -> AnimationClip {
    let n = times.len().min(poses.len());
    let joints = poses.iter().take(n).map(|p| p.len()).min().unwrap_or(0);
    if n <= 1 {
        return poses.first().map_or_else(
            || AnimationClip::empty(name, 1.0 / 30.0),
            |p| clip_from_pose(name, p),
        );
    }
    let times = &times[..n];
    let mut clip = AnimationClip::empty(name, times[n - 1]);
    if n > 1 && times[n - 1] > 0.0 {
        clip.sample_rate = ((n - 1) as f32 / times[n - 1]).round().max(1.0);
    }
    clip.tracks = (0..joints)
        .map(|j| {
            let mut rotations: Vec<Quat> = Vec::with_capacity(n);
            for p in &poses[..n] {
                let q = p.rotations[j];
                let q = match rotations.last() {
                    Some(prev) if prev.dot(q) < 0.0 => -q,
                    _ => q,
                };
                rotations.push(q);
            }
            JointTrack {
                joint: j as u32,
                translations: curve(
                    times,
                    poses[..n]
                        .iter()
                        .map(|p| p.translations[j])
                        .collect::<Vec<Vec3>>(),
                ),
                rotations: curve(times, rotations),
                scales: curve(
                    times,
                    poses[..n].iter().map(|p| p.scales[j]).collect::<Vec<Vec3>>(),
                ),
            }
        })
        .collect();
    clip
}

/// Key times of recorded `frames`. When every frame stores a simulation time, the keys are that
/// clock minus the first sample (seconds), and `fps` is ignored. Otherwise the times are the play
/// world's frame counter at `fps` when every frame has one and it rises, else the recording's
/// frame index (a paused frame records nothing, so the index skips no time). The first frame is
/// at 0.
#[must_use]
pub fn recording_times(frames: &[&RecordedFrame], fps: f32) -> Vec<f32> {
    if let Some(times) = frames
        .iter()
        .map(|frame| frame.sim_seconds)
        .collect::<Option<Vec<f64>>>()
    {
        let start = times.first().copied().unwrap_or(0.0);
        return times
            .into_iter()
            .map(|time| {
                let delta = time - start;
                if delta.is_finite() && delta > 0.0 {
                    delta as f32
                } else {
                    0.0
                }
            })
            .collect();
    }
    let fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        DEFAULT_FPS
    };
    let rising = |v: &[u64]| v.windows(2).all(|w| w[0] < w[1]);
    let play: Option<Vec<u64>> = frames.iter().map(|f| f.play_frame).collect();
    let counter = match play {
        Some(p) if rising(&p) => p,
        _ => {
            let index: Vec<u64> = frames.iter().map(|f| f.index).collect();
            if rising(&index) {
                index
            } else {
                (0..frames.len() as u64).collect()
            }
        }
    };
    let start = counter.first().copied().unwrap_or(0);
    counter.iter().map(|c| (c - start) as f32 / fps).collect()
}

/// A cooked clip file for `clip` on `skeleton` (the same container as imported and baked clips;
/// the asset id is derived from the clip's name).
///
/// # Errors
///
/// The clip does not encode.
pub fn encode_new_clip(clip: &AnimationClip, skeleton: &Skeleton) -> Result<Vec<u8>, String> {
    let payload = clip
        .to_compressed_cooked_payload(Some(skeleton), &CompressionSettings::default())
        .map_err(|e| format!("cannot encode {:?}: {e}", clip.name))?;
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of("regia_animation::AnimationClip"),
        asset_id: AssetId::sub_asset(AssetId::NIL, &format!("editor-clip/{}", clip.name)),
        importer_version: BATCH_IMPORTER_VERSION,
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    encode_cooked_file(&header, &payload).map_err(|e| format!("cannot encode {:?}: {e}", clip.name))
}

/// Checks a new clip's name: not empty, no control characters, at most [`MAX_NAME_BYTES`].
///
/// # Errors
///
/// `bad_clip_name`.
pub fn check_name(name: &str) -> Result<(), PanelError> {
    if name.trim().is_empty()
        || name.trim() != name
        || name.len() > MAX_NAME_BYTES
        || name.chars().any(char::is_control)
    {
        return Err(PanelError::new(
            "bad_clip_name",
            format!(
                "clip name {name:?} must be 1 to {MAX_NAME_BYTES} bytes without control characters or outer spaces"
            ),
        ));
    }
    Ok(())
}

/// The default file of clip `name` in the project at `root`.
#[must_use]
pub fn default_path(root: &Path, name: &str) -> PathBuf {
    root.join(CLIP_DIR).join(clip_file_name(name))
}

/// Builds the clip `request` asks for from the preview pose or the recorder, writes it, adds it
/// to the preview rig and opens it in the clip viewer (the Clip tab comes forward).
///
/// # Errors
///
/// `bad_clip_name`, `clip_exists` (the rig has a clip of this name), `no_pose` (the preview has
/// not evaluated a pose), `nothing_recorded`, `frame_out_of_range`, `skeleton_mismatch` (the pose
/// has another joint count than the preview skeleton), `no_project` (no path and no project),
/// `bad_path` (not a `.cooked` file), `file_exists`, `clip_write_failed`.
pub fn create_clip(world: &mut World, request: &NewClipRequest) -> Result<NewClip, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_new_clip").entered();
    check_name(&request.name)?;
    let root = crate::matgraph_editor::project_root(world);
    let mut editor = world.get_resource_or_insert_with(AnimEditor::default);
    let editor = &mut *editor;
    let rig = editor.rig.get_or_insert_with(PreviewRig::demo);
    if rig.clip(&request.name).is_some() && !request.overwrite {
        return Err(PanelError::new(
            "clip_exists",
            format!(
                "the preview rig already has a clip {:?}; pick another name or overwrite",
                request.name
            ),
        ));
    }
    let joints = rig.skeleton.len();
    let clip = match &request.source {
        NewClipSource::Pose => {
            let pose = &editor.preview.pose;
            if pose.is_empty() {
                return Err(PanelError::new(
                    "no_pose",
                    "the preview has not evaluated a pose yet; open a graph or a clip first",
                ));
            }
            check_joints(pose, joints)?;
            clip_from_pose(&request.name, pose)
        }
        NewClipSource::Recording { first, last, fps } => {
            let frames = editor.recorder.frames();
            if frames.is_empty() {
                return Err(PanelError::new(
                    "nothing_recorded",
                    "the recorder holds no frames",
                ));
            }
            if first > last || *last >= frames.len() {
                return Err(PanelError::new(
                    "frame_out_of_range",
                    format!(
                        "frames {first}..={last} are not within the {} recorded frames",
                        frames.len()
                    ),
                ));
            }
            let stretch: Vec<&RecordedFrame> = frames.range(*first..=*last).collect();
            for f in &stretch {
                check_joints(&f.pose, joints)?;
            }
            let times = recording_times(&stretch, *fps);
            let poses: Vec<&Pose> = stretch.iter().map(|f| &f.pose).collect();
            clip_from_frames(&request.name, &times, &poses)
        }
    };
    let path = match &request.path {
        Some(p) => p.clone(),
        None => default_path(
            &root.ok_or_else(|| PanelError::new("no_project", "open a project or pass a path"))?,
            &request.name,
        ),
    };
    if !path.to_string_lossy().ends_with(".cooked") {
        return Err(PanelError::new(
            "bad_path",
            format!("{} is not a .cooked file", path.display()),
        ));
    }
    if path.exists() && !request.overwrite {
        return Err(PanelError::new(
            "file_exists",
            format!("{} exists; pass overwrite to replace it", path.display()),
        ));
    }
    let write_failed = |e: String| PanelError::new("clip_write_failed", e);
    let bytes = encode_new_clip(&clip, &rig.skeleton).map_err(write_failed)?;
    // The rig gets the clip as the file stores it (quantized), so the preview matches the asset.
    let (_, stored) =
        regia_animation::cooked::load_cooked_clip(&bytes).map_err(|e| write_failed(e.to_string()))?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| write_failed(format!("cannot create {}: {e}", dir.display())))?;
    }
    crate::atomic_write::write_atomic(&path, &bytes).map_err(write_failed)?;
    let out = NewClip {
        clip: request.name.clone(),
        path: path.clone(),
        frames: match &request.source {
            NewClipSource::Pose => 1,
            NewClipSource::Recording { first, last, .. } => last - first + 1,
        },
        duration: stored.duration,
        joints: stored.tracks.len(),
    };
    match rig.clips.iter_mut().find(|c| c.name == request.name) {
        Some(slot) => *slot = Arc::new(stored),
        None => rig.clips.push(Arc::new(stored)),
    }
    editor.preview.reset();
    editor.ui.clip = Some(request.name.clone());
    editor.ui.scrub = 0.0;
    editor.ui.focus_clip_panel = true;
    editor.toast = tr!(
        "ed-anim-new-clip-written",
        "Wrote clip { $clip } to { $path }",
        clip = request.name.as_str(),
        path = path.display().to_string()
    );
    Ok(out)
}

fn check_joints(pose: &Pose, joints: usize) -> Result<(), PanelError> {
    if pose.len() != joints {
        return Err(PanelError::new(
            "skeleton_mismatch",
            format!(
                "the pose has {} joints but the preview skeleton has {joints}; preview the recorded character first",
                pose.len()
            ),
        ));
    }
    Ok(())
}

/// The recorder's New clip form (view state, not undoable).
#[derive(Clone, Debug, PartialEq)]
pub struct NewClipForm {
    /// The clip's name.
    pub name: String,
    /// Make it from the recording (else from the current pose).
    pub from_recording: bool,
    /// The first recorded frame.
    pub first: usize,
    /// The last recorded frame; past the end = the newest frame, following the recording.
    pub last: usize,
    /// Play frames per second of the recording.
    pub fps: f32,
    /// Replace an existing file and rig clip.
    pub overwrite: bool,
}

impl Default for NewClipForm {
    fn default() -> Self {
        Self {
            name: String::new(),
            from_recording: false,
            first: 0,
            last: usize::MAX,
            fps: DEFAULT_FPS,
            overwrite: false,
        }
    }
}

impl NewClipForm {
    /// The request this form makes, or `None` while it cannot make one (no valid name, nothing
    /// to take the clip from). `frames` = recorded frames, `has_pose` = the preview holds a pose.
    #[must_use]
    pub fn request(&self, frames: usize, has_pose: bool) -> Option<NewClipRequest> {
        check_name(&self.name).ok()?;
        let source = if self.from_recording {
            let last = self.last.min(frames.checked_sub(1)?);
            NewClipSource::Recording {
                first: self.first.min(last),
                last,
                fps: self.fps,
            }
        } else {
            has_pose.then_some(NewClipSource::Pose)?
        };
        Some(NewClipRequest {
            name: self.name.clone(),
            source,
            path: None,
            overwrite: self.overwrite,
        })
    }
}

/// The New clip section under the recorder: a name, the source (the current pose, or a range
/// of recorded frames at a frame rate), and Create clip. The request runs after the draw
/// ([`run_queued_request`]).
pub fn new_clip_ui(ui: &mut egui::Ui, editor: &mut AnimEditor) {
    let frames = editor.recorder.frames().len();
    let has_pose = !editor.preview.pose.is_empty();
    let form = &mut editor.ui.new_clip_form;
    let mut request = None;
    egui::CollapsingHeader::new(tr!("ed-anim-new-clip", "New clip"))
        .id_salt("anim-new-clip")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr!("ed-anim-new-clip-name", "Name"));
                let field = ui.add(crate::controls::floor_text_line(ui, &mut form.name));
                crate::a11y_audit::name(
                    field,
                    egui::WidgetType::TextEdit,
                    &tr!("ed-anim-new-clip-name-field", "New clip name"),
                );
            });
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut form.from_recording,
                    false,
                    tr!("ed-anim-new-clip-from-pose", "Current pose"),
                );
                ui.add_enabled_ui(frames > 0, |ui| {
                    ui.radio_value(
                        &mut form.from_recording,
                        true,
                        tr!("ed-anim-new-clip-from-recording", "Recorded frames"),
                    );
                });
            });
            if form.from_recording && frames > 0 {
                let newest = frames - 1;
                let mut last = form.last.min(newest);
                let mut first = form.first.min(last);
                ui.horizontal(|ui| {
                    let r = ui.add(egui::DragValue::new(&mut first).range(0..=last));
                    crate::a11y_audit::named_drag_value(
                        r,
                        &tr!("ed-anim-new-clip-first", "First recorded frame"),
                        first as f64,
                    );
                    let r = ui.add(egui::DragValue::new(&mut last).range(first..=newest));
                    crate::a11y_audit::named_drag_value(
                        r,
                        &tr!("ed-anim-new-clip-last", "Last recorded frame"),
                        last as f64,
                    );
                    let r = ui.add(egui::DragValue::new(&mut form.fps).range(1.0..=240.0));
                    crate::a11y_audit::named_drag_value(
                        r,
                        &tr!("ed-anim-new-clip-fps", "Recording frames per second"),
                        f64::from(form.fps),
                    );
                });
                form.first = first;
                form.last = if last == newest { usize::MAX } else { last };
            }
            ui.checkbox(
                &mut form.overwrite,
                tr!("ed-anim-new-clip-overwrite", "Replace an existing clip"),
            );
            let ready = form.request(frames, has_pose);
            if ui
                .add_enabled(
                    ready.is_some(),
                    egui::Button::new(tr!("ed-anim-new-clip-create", "Create clip")),
                )
                .on_disabled_hover_text(tr!(
                    "ed-anim-new-clip-needs",
                    "Name the clip, then preview a pose or record frames."
                ))
                .clicked()
            {
                request = ready;
            }
        });
    if request.is_some() {
        editor.ui.new_clip_request = request;
    }
}

/// Runs the request the New clip form queued in the editor's UI state ([`create_clip`]); an
/// error goes to the editor's toast.
pub fn run_queued_request(world: &mut World) {
    let queued = world
        .get_resource_mut::<AnimEditor>()
        .and_then(|mut e| e.ui.new_clip_request.take());
    let Some(request) = queued else {
        return;
    };
    if let Err(e) = create_clip(world, &request) {
        world.resource_mut::<AnimEditor>().toast = e.message;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posed(n: usize, x: f32, turn: f32) -> Pose {
        let mut p = Pose::from_identity(n);
        p.translations[0] = Vec3::new(x, 0.0, 0.0);
        p.rotations[1] = Quat::from_rotation_y(turn);
        p
    }

    /// ANI-11: a recorded stretch keys moving joints at the play frames' times and collapses
    /// still ones; rotations stay on one hemisphere; one pose is a static clip.
    #[test]
    fn new_clip_keys_a_recorded_stretch_and_collapses_still_joints() {
        let a = posed(3, 0.0, 0.0);
        let mut b = posed(3, 1.0, 0.5);
        b.rotations[1] = -b.rotations[1];
        let c = posed(3, 2.0, 1.0);
        let clip = clip_from_frames("Take", &[0.0, 0.5, 1.0], &[&a, &b, &c]);
        assert_eq!((clip.duration, clip.tracks.len()), (1.0, 3));
        assert!(
            matches!(clip.tracks[2].translations, TrackCurve::Static(_)),
            "still joint"
        );
        let TrackCurve::Animated { times, values, .. } = &clip.tracks[0].translations else {
            panic!("moving joint is keyed");
        };
        assert_eq!((times.as_slice(), values[1].x), ([0.0, 0.5, 1.0].as_slice(), 1.0));
        let TrackCurve::Animated { values: rot, .. } = &clip.tracks[1].rotations else {
            panic!("turning joint is keyed");
        };
        assert!(
            rot[0].dot(rot[1]) > 0.0 && rot[1].dot(rot[2]) > 0.0,
            "one hemisphere"
        );
        let one = clip_from_frames("Hold", &[0.0], &[&a]);
        assert!(one.duration > 0.0);
        assert!(
            one.tracks
                .iter()
                .all(|t| matches!(t.rotations, TrackCurve::Static(_)))
        );
    }

    /// ANI-11: a cooked new clip loads back with its name and keys.
    #[test]
    fn new_clip_file_round_trips_through_the_cooked_loader() {
        let rig = PreviewRig::demo();
        let n = rig.skeleton.len();
        let a = posed(n, 0.0, 0.0);
        let b = posed(n, 1.0, 0.4);
        let clip = clip_from_frames("Take", &[0.0, 0.25], &[&a, &b]);
        let bytes = encode_new_clip(&clip, &rig.skeleton).expect("encode");
        let (header, back) = regia_animation::cooked::load_cooked_clip(&bytes).expect("load");
        assert_eq!(
            header.asset_id,
            AssetId::sub_asset(AssetId::NIL, "editor-clip/Take")
        );
        assert_eq!(back.name, "Take");
        assert!((back.duration - 0.25).abs() < 1e-4);
        let mut pose = Pose::from_identity(n);
        back.sample_pose(0.25, &mut pose);
        assert!(
            (pose.translations[0].x - 1.0).abs() < 1e-2,
            "{:?}",
            pose.translations[0]
        );
        assert!(check_name("Take").is_ok());
        for bad in ["", " Take", "a\nb", &"x".repeat(MAX_NAME_BYTES + 1)] {
            assert_eq!(
                check_name(bad).map_err(|e| e.code),
                Err("bad_clip_name".to_string())
            );
        }
    }
}
