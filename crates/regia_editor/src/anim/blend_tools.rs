// SPDX-License-Identifier: MPL-2.0
//! Blend space authoring aids (`docs/specs/17-animation.md` § 5.10, ADR-13599): a preview point
//! that eases toward the value the user picks, a check that names why a sample cannot blend,
//! placing a sample where its clip's measured root motion puts it, and adding a sample by
//! dropping a cooked clip from the Content Browser onto the field.
//!
//! The pure parts ([`smooth_toward`], [`check_samples`], [`measure_clip`], [`placed_point`]) carry
//! no editor state; [`auto_place`] and [`drop_clip`] change the graph through [`super::edit`], so
//! both are one undo step each. The smoothed point is view state ([`SmoothedPoint`] in
//! [`super::AnimUi`]) and never reaches the undo stack.

use std::path::Path;
use std::sync::Arc;

use regia_animation::blendspace::{BlendSample1D, BlendSample2D};
use regia_animation::clip::AnimationClip;
use regia_ecs::prelude::*;

use super::model::{NodeId, NodeKind};
use super::{AnimDocs, AnimEditor, PreviewRig, edit, edited_clip};
use crate::data_panels::PanelError;
use crate::dnd::{ContentDrag, DropPayload, DropTarget, drop_verdict};

/// The Content Browser files the field takes: cooked clips (`<name>.cooked`).
pub const CLIP_FILTER: &str = "*.cooked";
/// The preview point's default half-life, seconds: it covers half the distance to the picked
/// value in this time.
pub const DEFAULT_HALF_LIFE: f32 = 0.12;
/// The longest half-life the smoothing control offers, seconds.
pub const MAX_HALF_LIFE: f32 = 2.0;
/// Below this distance on both axes the eased point lands on its target, so it settles in a
/// bounded number of frames instead of approaching forever.
const SETTLE: f32 = 1e-4;
/// A parameter that differs from the eased point by more than this was moved by something else
/// (the parameter list, the agent), and the point jumps to it.
const EXTERNAL: f32 = 1e-5;
/// Two samples closer than this on both axes sit on the same point.
const SAME_POINT: f32 = 1e-6;

/// One exponential-decay step from `current` toward `target` over `dt` seconds: the remaining
/// distance halves every `half_life` seconds, so the result does not depend on how the time is
/// split into frames. A half-life of zero (or below) returns `target`; a step of zero (or a
/// non-finite one) returns `current`.
#[must_use]
pub fn smooth_toward(current: [f32; 2], target: [f32; 2], dt: f32, half_life: f32) -> [f32; 2] {
    if !target.iter().all(|v| v.is_finite()) {
        return current;
    }
    if half_life.is_nan() || half_life <= 0.0 || !current.iter().all(|v| v.is_finite()) {
        return target;
    }
    if dt.is_nan() || dt <= 0.0 || !dt.is_finite() {
        return current;
    }
    let keep = 0.5f32.powf(dt / half_life);
    let next = [
        target[0] + (current[0] - target[0]) * keep,
        target[1] + (current[1] - target[1]) * keep,
    ];
    if (next[0] - target[0]).abs() < SETTLE && (next[1] - target[1]).abs() < SETTLE {
        target
    } else {
        next
    }
}

/// The eased preview point of the blend space the inspector shows (view state).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmoothedPoint {
    /// The node it belongs to; another node resets it.
    pub node: Option<NodeId>,
    /// The value the user picked (the crosshair).
    pub target: [f32; 2],
    /// The value the preview samples (the dot), easing toward `target`.
    pub point: [f32; 2],
    /// Seconds to cover half the remaining distance (0 = no smoothing).
    pub half_life: f32,
    /// The egui frame the point last stepped on (a panel can draw twice in one frame).
    frame: Option<u64>,
}

impl Default for SmoothedPoint {
    fn default() -> Self {
        Self {
            node: None,
            target: [0.0; 2],
            point: [0.0; 2],
            half_life: DEFAULT_HALF_LIFE,
            frame: None,
        }
    }
}

impl SmoothedPoint {
    /// Follows `node` whose parameters currently read `params`: another node, or parameters that
    /// something else moved, put both the point and the target on `params`. A parameter that is not
    /// finite reads as 0, so the point stays a place on the field.
    pub fn sync(&mut self, node: NodeId, params: [f32; 2]) {
        let params = params.map(|v| if v.is_finite() { v } else { 0.0 });
        let moved =
            (params[0] - self.point[0]).abs() > EXTERNAL || (params[1] - self.point[1]).abs() > EXTERNAL;
        if self.node != Some(node) || moved {
            self.node = Some(node);
            self.target = params;
            self.point = params;
        }
    }

    /// Sets the value the point eases toward (non-finite values are ignored).
    pub fn set_target(&mut self, target: [f32; 2]) {
        if target.iter().all(|v| v.is_finite()) {
            self.target = target;
        }
    }

    /// Advances the point `dt` seconds and returns it.
    pub fn step(&mut self, dt: f32) -> [f32; 2] {
        self.point = smooth_toward(self.point, self.target, dt, self.half_life);
        self.point
    }

    /// [`Self::step`] at most once per egui `frame`; a second call in the same frame returns the
    /// point unchanged.
    pub fn step_frame(&mut self, frame: u64, dt: f32) -> [f32; 2] {
        if self.frame != Some(frame) {
            self.frame = Some(frame);
            self.step(dt);
        }
        self.point
    }

    /// Whether the point has reached its target.
    #[must_use]
    pub fn settled(&self) -> bool {
        self.point == self.target
    }
}

/// Why a sample cannot blend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleProblem {
    /// Its position is NaN or infinite.
    NonFinite,
    /// It names no clip.
    NoClip,
    /// It names a clip the preview rig does not have.
    MissingClip,
    /// An earlier sample sits on the same point.
    Duplicate,
    /// A 2D sample that no triangle of the triangulation uses (it is collinear with the others),
    /// so no blend reaches it.
    NotTriangulated,
}

impl SampleProblem {
    /// The machine-readable code (`editor.anim_blend_space` op `check`).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NonFinite => "non_finite",
            Self::NoClip => "no_clip",
            Self::MissingClip => "missing_clip",
            Self::Duplicate => "duplicate_point",
            Self::NotTriangulated => "not_triangulated",
        }
    }

    /// The reason shown next to the sample.
    #[must_use]
    pub fn reason(self) -> String {
        match self {
            Self::NonFinite => tr!(
                "ed-anim-bs-problem-non-finite",
                "its position is not a finite number"
            ),
            Self::NoClip => tr!("ed-anim-bs-problem-no-clip", "it names no clip"),
            Self::MissingClip => tr!(
                "ed-anim-bs-problem-missing-clip",
                "the preview rig has no clip of this name"
            ),
            Self::Duplicate => tr!(
                "ed-anim-bs-problem-duplicate",
                "another sample sits on the same point"
            ),
            Self::NotTriangulated => tr!(
                "ed-anim-bs-problem-not-triangulated",
                "it lies on a line with the other samples, so no triangle reaches it"
            ),
        }
    }
}

/// The problem of each sample (`None` = valid), first match in [`SampleProblem`]'s order.
///
/// `points` and `clips` are the samples' positions and clip names, `known` the preview rig's
/// clip names, `triangles` the 2D triangulation (`None` for a 1D space). A 2D space with fewer
/// than three valid samples has no triangles by construction and is not flagged for it.
#[must_use]
pub fn check_samples(
    points: &[[f32; 2]],
    clips: &[String],
    known: &[String],
    triangles: Option<&[[usize; 3]]>,
) -> Vec<Option<SampleProblem>> {
    let mut out: Vec<Option<SampleProblem>> = Vec::with_capacity(points.len());
    for (i, p) in points.iter().enumerate() {
        let clip = clips.get(i).map_or("", String::as_str);
        let problem = if !p.iter().all(|v| v.is_finite()) {
            Some(SampleProblem::NonFinite)
        } else if clip.is_empty() {
            Some(SampleProblem::NoClip)
        } else if !known.iter().any(|k| k == clip) {
            Some(SampleProblem::MissingClip)
        } else if points[..i]
            .iter()
            .any(|q| (q[0] - p[0]).abs() < SAME_POINT && (q[1] - p[1]).abs() < SAME_POINT)
        {
            Some(SampleProblem::Duplicate)
        } else {
            None
        };
        out.push(problem);
    }
    if let Some(triangles) = triangles {
        let valid = out.iter().filter(|p| p.is_none()).count();
        if valid >= 3 {
            for (i, problem) in out.iter_mut().enumerate() {
                if problem.is_none() && !triangles.iter().any(|t| t.contains(&i)) {
                    *problem = Some(SampleProblem::NotTriangulated);
                }
            }
        }
    }
    out
}

/// A clip's average root motion over one playthrough.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measured {
    /// Ground-plane velocity `[x, z]`, meters per second.
    pub velocity: [f32; 2],
    /// Its length, meters per second.
    pub speed: f32,
    /// Heading in degrees: 0 along +Z, 90 along +X (`atan2(x, z)`); 0 when the clip stands still.
    pub direction: f32,
    /// Whether the clip has a root-motion track (without one it measures as standing still).
    pub root_motion: bool,
}

/// Measures `clip`'s root motion from its first to its last frame divided by its duration.
#[must_use]
pub fn measure_clip(clip: &AnimationClip) -> Measured {
    let mut out = Measured {
        velocity: [0.0; 2],
        speed: 0.0,
        direction: 0.0,
        root_motion: clip.root_motion.is_some(),
    };
    if clip.duration.is_nan() || clip.duration <= 0.0 || !clip.duration.is_finite() {
        return out;
    }
    let Some((delta, _)) = clip.root_motion_delta_full(0.0, clip.duration, false) else {
        return out;
    };
    let velocity = [delta.x / clip.duration, delta.z / clip.duration];
    if !velocity.iter().all(|v| v.is_finite()) {
        return out;
    }
    out.velocity = velocity;
    out.speed = velocity[0].hypot(velocity[1]);
    if out.speed > SETTLE {
        out.direction = velocity[0].atan2(velocity[1]).to_degrees();
    }
    out
}

/// Which measured quantities the two axes of a 2D space take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceAxes {
    /// X = sideways velocity, Y = forward velocity (m/s).
    Velocity,
    /// X = heading in degrees, Y = speed (m/s).
    DirectionSpeed,
}

impl PlaceAxes {
    /// The protocol name (`velocity`, `direction_speed`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Velocity => "velocity",
            Self::DirectionSpeed => "direction_speed",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "velocity" => Some(Self::Velocity),
            "direction_speed" => Some(Self::DirectionSpeed),
            _ => None,
        }
    }

    /// The axes a 2D space whose X parameter is `param_x` most likely means: a heading when the
    /// name speaks of a direction or an angle, else a velocity.
    #[must_use]
    pub fn for_param(param_x: &str) -> Self {
        let lower = param_x.to_ascii_lowercase();
        if ["dir", "angle", "heading", "yaw"]
            .iter()
            .any(|w| lower.contains(w))
        {
            Self::DirectionSpeed
        } else {
            Self::Velocity
        }
    }
}

fn round3(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

/// Where a clip measured as `m` goes: a 1D space takes its speed; a 2D space its velocity or
/// its heading and speed (`axes`). Rounded to 1 mm/s or 0.001 degree.
#[must_use]
pub fn placed_point(m: &Measured, one_d: bool, axes: PlaceAxes) -> [f32; 2] {
    if one_d {
        return [round3(m.speed), 0.0];
    }
    match axes {
        PlaceAxes::Velocity => [round3(m.velocity[0]), round3(m.velocity[1])],
        PlaceAxes::DirectionSpeed => [round3(m.direction), round3(m.speed)],
    }
}

/// A blend space node's samples as the field draws them.
#[derive(Clone, Debug, PartialEq)]
pub struct SpaceView {
    /// A 1D space (points are `[value, 0]`).
    pub one_d: bool,
    /// Sample positions.
    pub points: Vec<[f32; 2]>,
    /// Sample clip names.
    pub clips: Vec<String>,
    /// The (X) parameter.
    pub param_x: String,
    /// The triangulation of a 2D space.
    pub triangles: Option<Vec<[usize; 3]>>,
}

impl SpaceView {
    /// The view of `kind`, when it is a blend space.
    #[must_use]
    pub fn of(kind: &NodeKind) -> Option<Self> {
        match kind {
            NodeKind::BlendSpace1D(b) => Some(Self {
                one_d: true,
                points: b.space.samples.iter().map(|s| [s.value, 0.0]).collect(),
                clips: b.space.samples.iter().map(|s| s.clip.clone()).collect(),
                param_x: b.space.param.clone(),
                triangles: None,
            }),
            NodeKind::BlendSpace2D(b) => {
                let mut tri = b.space.clone();
                tri.triangulate();
                Some(Self {
                    one_d: false,
                    points: b.space.samples.iter().map(|s| s.point).collect(),
                    clips: b.space.samples.iter().map(|s| s.clip.clone()).collect(),
                    param_x: b.space.param_x.clone(),
                    triangles: Some(tri.triangles),
                })
            }
            _ => None,
        }
    }

    /// [`check_samples`] against the rig's clip names.
    #[must_use]
    pub fn problems(&self, known: &[String]) -> Vec<Option<SampleProblem>> {
        check_samples(&self.points, &self.clips, known, self.triangles.as_deref())
    }
}

/// `kind` with sample `index` (or a new sample, when `None`) set to `clip` at `point`; returns
/// the changed kind and the sample's index.
///
/// # Errors
///
/// `kind` is not a blend space, or `index` is past its samples.
pub fn with_sample(
    kind: &NodeKind,
    index: Option<usize>,
    clip: &str,
    point: [f32; 2],
) -> Result<(NodeKind, usize), PanelError> {
    let range = |len: usize, i: usize| {
        PanelError::new(
            "sample_out_of_range",
            format!("sample {i} does not exist; the space has {len} samples"),
        )
    };
    match kind.clone() {
        NodeKind::BlendSpace1D(mut b) => {
            let i = match index {
                Some(i) => {
                    let len = b.space.samples.len();
                    let s = b.space.samples.get_mut(i).ok_or_else(|| range(len, i))?;
                    s.value = point[0];
                    s.clip = clip.to_string();
                    i
                }
                None => {
                    b.space.samples.push(BlendSample1D {
                        value: point[0],
                        clip: clip.to_string(),
                    });
                    b.space.samples.len() - 1
                }
            };
            Ok((NodeKind::BlendSpace1D(b), i))
        }
        NodeKind::BlendSpace2D(mut b) => {
            let i = match index {
                Some(i) => {
                    let len = b.space.samples.len();
                    let s = b.space.samples.get_mut(i).ok_or_else(|| range(len, i))?;
                    s.point = point;
                    s.clip = clip.to_string();
                    i
                }
                None => {
                    b.space.samples.push(BlendSample2D {
                        point,
                        clip: clip.to_string(),
                    });
                    b.space.samples.len() - 1
                }
            };
            Ok((NodeKind::BlendSpace2D(b), i))
        }
        _ => Err(not_a_blend_space()),
    }
}

fn not_a_blend_space() -> PanelError {
    PanelError::new("not_a_blend_space", "the node is not a 1D or 2D blend space")
}

/// The kind of blend space node `node` in `docs`.
///
/// # Errors
///
/// `unknown_node` or `not_a_blend_space`.
pub fn blend_kind(docs: &AnimDocs, node: NodeId) -> Result<NodeKind, PanelError> {
    let n = docs
        .graph
        .node(node)
        .map_err(|e| PanelError::new("unknown_node", e))?;
    if SpaceView::of(&n.kind).is_none() {
        return Err(not_a_blend_space());
    }
    Ok(n.kind.clone())
}

/// A sample placed by [`auto_place_kind`].
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    /// The sample's index.
    pub index: usize,
    /// Its clip.
    pub clip: String,
    /// Where it went.
    pub point: [f32; 2],
    /// The clip's measurement.
    pub measured: Measured,
    /// The axes used (2D).
    pub axes: PlaceAxes,
    /// The node's kind with the sample placed.
    pub kind: NodeKind,
}

/// Places sample `index` (or a new sample when `None`) of blend space `kind` by `clip`'s measured
/// root motion (the clip with the rig's authoring edits applied). `clip` defaults to the sample's
/// own clip; `axes` defaults to [`PlaceAxes::for_param`].
///
/// # Errors
///
/// `not_a_blend_space`, `sample_out_of_range`, `no_clip` (no clip given for a new sample, or the
/// sample names none), `unknown_clip`.
pub fn auto_place_kind(
    kind: &NodeKind,
    rig: &PreviewRig,
    docs: &AnimDocs,
    index: Option<usize>,
    clip: Option<&str>,
    axes: Option<PlaceAxes>,
) -> Result<Placed, PanelError> {
    let view = SpaceView::of(kind).ok_or_else(not_a_blend_space)?;
    if let Some(i) = index
        && i >= view.points.len()
    {
        return Err(PanelError::new(
            "sample_out_of_range",
            format!(
                "sample {i} does not exist; the space has {} samples",
                view.points.len()
            ),
        ));
    }
    let name = clip
        .map(str::to_string)
        .or_else(|| index.and_then(|i| view.clips.get(i).cloned()))
        .filter(|n| !n.is_empty())
        .ok_or_else(|| PanelError::new("no_clip", "name a clip to place"))?;
    let source = rig
        .clip(&name)
        .ok_or_else(|| PanelError::new("unknown_clip", format!("the preview rig has no clip {name:?}")))?;
    let measured = measure_clip(&edited_clip(source, &docs.edits));
    let axes = axes.unwrap_or_else(|| PlaceAxes::for_param(&view.param_x));
    let point = placed_point(&measured, view.one_d, axes);
    let (kind, index) = with_sample(kind, index, &name, point)?;
    Ok(Placed {
        index,
        clip: name,
        point,
        measured,
        axes,
        kind,
    })
}

/// [`auto_place_kind`] on node `node` of the open graph, as one undo step.
///
/// # Errors
///
/// `unknown_node` and the errors of [`auto_place_kind`].
pub fn auto_place(
    world: &mut World,
    node: NodeId,
    index: Option<usize>,
    clip: Option<&str>,
    axes: Option<PlaceAxes>,
) -> Result<Placed, PanelError> {
    let placed = {
        let mut editor = world.get_resource_or_insert_with(AnimEditor::default);
        let editor = &mut *editor;
        let kind = blend_kind(&editor.docs, node)?;
        let rig = editor.rig.get_or_insert_with(PreviewRig::demo);
        auto_place_kind(&kind, rig, &editor.docs, index, clip, axes)?
    };
    let kind = placed.kind.clone();
    edit(
        world,
        &format!("auto-place sample {}", placed.index),
        None,
        move |docs| docs.graph.set_kind(node, kind),
    )
    .map_err(|e| PanelError::new("edit_failed", e))?;
    Ok(placed)
}

/// A clip added to a blend space by [`drop_clip`].
#[derive(Clone, Debug, PartialEq)]
pub struct Dropped {
    /// The new sample's index.
    pub index: usize,
    /// The clip's name (from the file).
    pub clip: String,
    /// Where the sample went.
    pub point: [f32; 2],
    /// Whether the clip was added to the preview rig (false: the rig already had a clip of
    /// this name, which the sample now uses).
    pub loaded: bool,
}

/// Adds a sample for the cooked clip `drag` (read from `file`) to blend space `node` at `point`:
/// the clip joins the preview rig when the rig lacks a clip of its name, and the sample is one
/// undo step.
///
/// # Errors
///
/// `unknown_node`, `not_a_blend_space`, the Content Browser drop codes (`drop_asset_filter`),
/// `clip_unreadable` (the file cannot be read or is not a cooked clip), `clip_skeleton_mismatch`
/// (a track targets a joint the preview skeleton lacks), `non_finite`.
pub fn drop_clip(
    world: &mut World,
    node: NodeId,
    drag: &ContentDrag,
    file: &Path,
    point: [f32; 2],
) -> Result<Dropped, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_blend_drop_clip").entered();
    let kind = blend_kind(&world.get_resource_or_insert_with(AnimEditor::default).docs, node)?;
    drop_verdict(
        world,
        DropTarget::BlendSpace {
            clip_filter: CLIP_FILTER,
        },
        DropPayload::Asset(drag),
    )?;
    if !point.iter().all(|v| v.is_finite()) {
        return Err(PanelError::new("non_finite", "the drop point is not finite"));
    }
    let unreadable =
        |e: String| PanelError::new("clip_unreadable", format!("cannot load {}: {e}", file.display()));
    let bytes = std::fs::read(file).map_err(|e| unreadable(e.to_string()))?;
    let (_, clip) =
        regia_animation::cooked::load_cooked_clip(&bytes).map_err(|e| unreadable(e.to_string()))?;
    let name = clip.name.clone();
    let loaded = {
        let mut editor = world.resource_mut::<AnimEditor>();
        let editor = &mut *editor;
        let rig = editor.rig.get_or_insert_with(PreviewRig::demo);
        let joints = rig.skeleton.len();
        if let Some(t) = clip.tracks.iter().find(|t| t.joint as usize >= joints) {
            return Err(PanelError::new(
                "clip_skeleton_mismatch",
                format!(
                    "clip {name:?} animates joint {} but the preview skeleton has {joints} joints",
                    t.joint
                ),
            ));
        }
        if rig.clip(&name).is_some() {
            false
        } else {
            rig.clips.push(Arc::new(clip));
            editor.preview.reset();
            true
        }
    };
    let (kind, index) = with_sample(&kind, None, &name, point)?;
    edit(world, &format!("drop clip {name}"), None, move |docs| {
        docs.graph.set_kind(node, kind)
    })
    .map_err(|e| PanelError::new("edit_failed", e))?;
    Ok(Dropped {
        index,
        clip: name,
        point,
        loaded,
    })
}

/// A drop on a blend field, queued by the inspector and run by the panel after the draw (it
/// reads a file and changes the rig, which the draw only borrows).
#[derive(Clone, Debug, PartialEq)]
pub struct BlendDrop {
    /// The blend space node.
    pub node: NodeId,
    /// The dropped file, project-relative.
    pub path: String,
    /// Its Content Browser kind.
    pub kind: crate::dnd::ContentKind,
    /// The snapped drop point.
    pub point: [f32; 2],
}

/// Eases the inspector's blend space preview: follows node `node` whose parameters read
/// `picked`, steps the point once per egui frame and draws the smoothing control. Returns the
/// point the preview samples this frame (the caller writes it to the parameters).
pub(crate) fn ease_preview_ui(
    ui: &mut egui::Ui,
    node: NodeId,
    picked: [f32; 2],
    state: &mut SmoothedPoint,
) -> [f32; 2] {
    let _span = tracing::trace_span!(target: "regia_editor", "anim_blend_ease").entered();
    state.sync(node, picked);
    let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
    let point = state.step_frame(ui.ctx().cumulative_frame_nr(), dt);
    if !state.settled() {
        ui.ctx().request_repaint();
    }
    ui.horizontal(|ui| {
        ui.label(tr!("ed-anim-bs-smoothing", "Preview smoothing"));
        let r = ui.add(
            egui::DragValue::new(&mut state.half_life)
                .range(0.0..=MAX_HALF_LIFE)
                .speed(0.01),
        );
        crate::a11y_audit::named_drag_value(
            r,
            &tr!(
                "ed-anim-bs-smoothing-name",
                "Preview smoothing half-life in seconds (0 = none)"
            ),
            f64::from(state.half_life),
        );
    });
    point
}

/// The 2D Auto-place axes control: by the X parameter's name, by velocity, or by heading and
/// speed.
pub(crate) fn axes_ui(ui: &mut egui::Ui, node: NodeId, axes: &mut Option<PlaceAxes>) {
    let label = |a: Option<PlaceAxes>| match a {
        None => tr!("ed-anim-bs-axes-auto", "By parameter name"),
        Some(PlaceAxes::Velocity) => tr!("ed-anim-bs-axes-velocity", "Sideways and forward velocity"),
        Some(PlaceAxes::DirectionSpeed) => tr!("ed-anim-bs-axes-direction", "Heading and speed"),
    };
    ui.horizontal(|ui| {
        ui.label(tr!("ed-anim-bs-axes", "Auto-place axes"));
        let combo = egui::ComboBox::from_id_salt(("bs-axes", node))
            .selected_text(label(*axes))
            .show_ui(ui, |ui| {
                for option in [None, Some(PlaceAxes::Velocity), Some(PlaceAxes::DirectionSpeed)] {
                    ui.selectable_value(axes, option, label(option));
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!("ed-anim-bs-axes-name", "Auto-place axes"),
        );
    });
}

/// One sample row's aids: its problem in the error color, and an Auto-place button that places
/// the sample by its clip's measured motion. Returns the node's new kind when the button was
/// pressed and the placement succeeded; a failure shows under the rows ([`place_error_ui`]).
pub(crate) fn sample_aids_ui(
    ui: &mut egui::Ui,
    node: NodeId,
    index: usize,
    kind: &NodeKind,
    problem: Option<SampleProblem>,
    (rig, docs): (&PreviewRig, &AnimDocs),
    axes: Option<PlaceAxes>,
) -> Option<NodeKind> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let mut out = None;
    let pressed = ui
        .add(crate::controls::floor_button(
            ui,
            tr!("ed-anim-bs-auto-place", "Auto-place"),
        ))
        .on_hover_text(tr!(
            "ed-anim-bs-auto-place-hint",
            "Place sample { $n } where its clip's measured root motion puts it",
            n = index + 1
        ))
        .clicked();
    if pressed {
        let error_id = egui::Id::new(("bs-place-error", node));
        match auto_place_kind(kind, rig, docs, Some(index), None, axes) {
            Ok(placed) => {
                ui.data_mut(|d| d.remove::<String>(error_id));
                out = Some(placed.kind);
            }
            Err(e) => {
                ui.data_mut(|d| {
                    d.insert_temp(error_id, e.message);
                });
            }
        }
    }
    if let Some(p) = problem {
        ui.colored_label(
            tokens.error,
            tr!(
                "ed-anim-bs-invalid-reason",
                "Invalid: { $reason }",
                reason = p.reason()
            ),
        );
    }
    out
}

/// The last Auto-place failure of node `node`, in the error color.
pub(crate) fn place_error_ui(ui: &mut egui::Ui, node: NodeId) {
    let error_id = egui::Id::new(("bs-place-error", node));
    if let Some(message) = ui.data(|d| d.get_temp::<String>(error_id)) {
        ui.colored_label(crate::theme::ui_tokens(ui.ctx()).error, message);
    }
}

/// Runs the drop a blend space canvas queued in the editor's UI state: resolves the dropped path
/// under the project and adds the clip ([`drop_clip`]). The outcome goes to the editor's toast.
pub fn run_queued_drop(world: &mut World) {
    let queued = world
        .get_resource_mut::<AnimEditor>()
        .and_then(|mut e| e.ui.blend_drop.take());
    let Some(queued) = queued else {
        return;
    };
    let file = super::graph_panel::resolve_path(world, &queued.path);
    let drag = ContentDrag {
        path: queued.path.clone(),
        kind: queued.kind,
    };
    let toast = match drop_clip(world, queued.node, &drag, &file, queued.point) {
        Ok(d) => tr!(
            "ed-anim-bs-dropped",
            "Added { $clip } as sample { $n }",
            clip = d.clip,
            n = d.index + 1
        ),
        Err(e) => e.message,
    };
    world.resource_mut::<AnimEditor>().toast = toast;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ANI-10: the preview point eases toward the picked value with a half-life (half the
    /// distance per half-life, independent of the frame split), lands on it in a bounded number
    /// of frames, and jumps when the parameter is moved elsewhere.
    #[test]
    fn blend_preview_point_eases_toward_the_picked_value_and_settles() {
        let half = smooth_toward([0.0, 0.0], [1.0, 2.0], 0.1, 0.1);
        assert!(
            (half[0] - 0.5).abs() < 1e-6 && (half[1] - 1.0).abs() < 1e-6,
            "{half:?}"
        );
        let mut split = [0.0, 0.0];
        for _ in 0..4 {
            split = smooth_toward(split, [1.0, 2.0], 0.025, 0.1);
        }
        assert!(
            (split[0] - half[0]).abs() < 1e-5,
            "frame split changes the result: {split:?}"
        );
        assert_eq!(
            smooth_toward([0.0, 0.0], [1.0, 2.0], 0.1, 0.0),
            [1.0, 2.0],
            "no smoothing"
        );
        assert_eq!(
            smooth_toward([0.3, 0.0], [1.0, 2.0], 0.0, 0.1),
            [0.3, 0.0],
            "no time"
        );
        assert_eq!(smooth_toward([0.3, 0.0], [f32::NAN, 2.0], 0.1, 0.1), [0.3, 0.0]);

        let mut p = SmoothedPoint::default();
        p.sync(7, [0.0, 0.0]);
        p.set_target([1.0, 0.0]);
        let mut frames = 0;
        while !p.settled() {
            p.step(1.0 / 60.0);
            frames += 1;
            assert!(frames < 600, "never settles");
        }
        assert_eq!(p.point, [1.0, 0.0]);
        assert!(frames > 5, "the point lags the cursor ({frames} frames)");
        // Two draws in one egui frame step once.
        p.set_target([2.0, 0.0]);
        let once = p.step_frame(41, 1.0 / 60.0);
        assert_eq!(p.step_frame(41, 1.0 / 60.0), once);
        assert!(once[0] < 2.0);
        // A parameter moved elsewhere (the parameter list, the agent) puts the point on it.
        p.sync(7, [5.0, 5.0]);
        assert_eq!((p.point, p.target), ([5.0, 5.0], [5.0, 5.0]));
        // Another node resets it.
        p.sync(8, [5.0, 5.0]);
        assert_eq!(p.node, Some(8));
    }

    /// ANI-10: each invalid sample gets a reason; valid ones get none.
    #[test]
    fn blend_sample_check_names_why_a_sample_is_invalid() {
        let known = vec!["Idle".to_string(), "Walk".to_string(), "Run".to_string()];
        let s = |v: &[&str]| v.iter().map(|c| (*c).to_string()).collect::<Vec<_>>();
        let points = [
            [0.0, 0.0],
            [f32::NAN, 0.0],
            [1.0, 0.0],
            [2.0, 0.0],
            [0.0, 0.0],
            [3.0, 0.0],
        ];
        let got = check_samples(
            &points,
            &s(&["Idle", "Walk", "", "Fly", "Run", "Run"]),
            &known,
            None,
        );
        assert_eq!(
            got,
            vec![
                None,
                Some(SampleProblem::NonFinite),
                Some(SampleProblem::NoClip),
                Some(SampleProblem::MissingClip),
                Some(SampleProblem::Duplicate),
                None,
            ]
        );
        // 2D: a sample on the line through two others gets no triangle.
        let mut space = regia_animation::blendspace::BlendSpace2D {
            param_x: "x".into(),
            param_y: "y".into(),
            samples: [[0.0, 0.0], [2.0, 0.0], [0.0, 2.0], [4.0, 0.0]]
                .iter()
                .zip(["Idle", "Walk", "Run", "Run"])
                .map(|(p, c)| BlendSample2D {
                    point: *p,
                    clip: c.into(),
                })
                .collect(),
            triangles: Vec::new(),
        };
        space.triangulate();
        let view = SpaceView::of(&NodeKind::BlendSpace2D(
            regia_animation::graph::BlendSpace2DNode {
                space: space.clone(),
                sync_group: None,
            },
        ))
        .expect("2d view");
        let problems = view.problems(&known);
        assert!(problems.iter().take(3).all(Option::is_none), "{problems:?}");
        let collinear = [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]];
        let got = check_samples(&collinear, &s(&["Idle", "Walk", "Run"]), &known, Some(&[]));
        assert!(
            got.iter().all(|p| *p == Some(SampleProblem::NotTriangulated)),
            "{got:?}"
        );
        for p in [
            SampleProblem::NonFinite,
            SampleProblem::NoClip,
            SampleProblem::MissingClip,
            SampleProblem::Duplicate,
            SampleProblem::NotTriangulated,
        ] {
            assert!(p.code().bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
            assert!(!p.reason().is_empty());
        }
    }

    /// ANI-10: the demo Walk (1.4 m/s along +Z) and Run (4.5 m/s) measure at their speeds; Idle,
    /// without root motion, at zero; the axes follow the parameter's name.
    #[test]
    fn blend_auto_place_measures_clip_speed_and_direction() {
        let rig = PreviewRig::demo();
        let walk = measure_clip(rig.clip("Walk").expect("walk"));
        assert!(walk.root_motion);
        assert!((walk.speed - 1.4).abs() < 0.02, "{walk:?}");
        assert!(walk.direction.abs() < 1.0, "{walk:?}");
        let run = measure_clip(rig.clip("Run").expect("run"));
        assert!((run.speed - 4.5).abs() < 0.05, "{run:?}");
        let idle = measure_clip(rig.clip("Idle").expect("idle"));
        assert_eq!((idle.speed, idle.root_motion), (0.0, false));
        assert_eq!(placed_point(&walk, true, PlaceAxes::Velocity)[1], 0.0);
        assert!((placed_point(&walk, true, PlaceAxes::Velocity)[0] - 1.4).abs() < 0.02);
        let dir = placed_point(&run, false, PlaceAxes::DirectionSpeed);
        assert!(dir[0].abs() < 1.0 && (dir[1] - 4.5).abs() < 0.05, "{dir:?}");
        assert_eq!(PlaceAxes::for_param("MoveDirection"), PlaceAxes::DirectionSpeed);
        assert_eq!(PlaceAxes::for_param("velocity_x"), PlaceAxes::Velocity);
        assert_eq!(
            PlaceAxes::parse(PlaceAxes::DirectionSpeed.name()),
            Some(PlaceAxes::DirectionSpeed)
        );
    }

    #[test]
    fn a_smoothed_point_recovers_from_a_parameter_that_is_not_a_number() {
        let mut p = SmoothedPoint::default();
        p.sync(7, [f32::NAN, 0.5]);
        assert!(p.point.iter().all(|v| v.is_finite()), "{:?}", p.point);
        assert!(p.settled(), "no endless repaint");
        p.sync(7, [1.0, 0.0]);
        assert_eq!(p.point, [1.0, 0.0]);
    }
}
